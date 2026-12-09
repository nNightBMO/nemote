//! claude-at — отправляет сообщение Claude Code или OpenCode в заданное время
//! (разово или по повтору).
//!
//! Задачи хранятся файлами в каталоге состояния. Выполняет их фоновый процесс
//! `claude-at daemon`: либо системная служба, либо отдельный процесс, который
//! CLI запускает сам, когда служба выключена.

mod paths;
mod platform;
mod provider;
mod service;

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chrono::{DateTime, Local, TimeZone};
use fs2::FileExt;
use serde::{Deserialize, Serialize};

use provider::Provider;

/// Переменные окружения, которые задача запоминает при создании: нужны демону,
/// чтобы найти CLI, показать уведомление и напечатать текст в активное окно.
const CAPTURED_ENV: &[&str] = &[
    "PATH",
    "HOME",
    "USERPROFILE",
    "HOMEDRIVE",
    "HOMEPATH",
    "APPDATA",
    "LOCALAPPDATA",
    "WAYLAND_DISPLAY",
    "DISPLAY",
    "DBUS_SESSION_BUS_ADDRESS",
    "XDG_RUNTIME_DIR",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_STATE_HOME",
    "CLAUDE_CONFIG_DIR",
    "OPENCODE_CONFIG",
    "OPENCODE_CONFIG_CONTENT",
    "OPENCODE_DB",
];

type Result<T> = std::result::Result<T, String>;

macro_rules! bail {
    ($($arg:tt)*) => { return Err(format!($($arg)*)) };
}

// ---------- задачи ----------

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "lowercase")]
enum Mode {
    Continue,
    New,
    Keys,
    Resume,
    Minimum,
}

impl Mode {
    fn name(self) -> &'static str {
        match self {
            Mode::Continue => "continue",
            Mode::New => "new",
            Mode::Keys => "keys",
            Mode::Resume => "session",
            Mode::Minimum => "minimum",
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug)]
#[serde(tag = "kind", rename_all = "lowercase")]
enum Repeat {
    Daily { hour: u32, minute: u32 },
    Every { secs: i64 },
}

#[derive(Serialize, Deserialize, Clone, Debug)]
struct Job {
    id: String,
    text: String,
    mode: Mode,
    workdir: PathBuf,
    session: Option<String>,
    label: Option<String>,
    /// Время следующей отправки, unix-секунды
    next: i64,
    repeat: Option<Repeat>,
    /// Время, как его ввёл пользователь (для вывода)
    when: String,
    env: BTreeMap<String, String>,
    #[serde(default)]
    provider: Provider,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    model: Option<String>,
}

impl Job {
    fn schedule(&self) -> String {
        match self.repeat {
            None => "разово".into(),
            Some(Repeat::Daily { .. }) => format!("каждый день в {}", self.when),
            Some(Repeat::Every { .. }) => {
                format!("каждые {}", self.when.trim_start_matches('+'))
            }
        }
    }

    fn target(&self) -> String {
        let mut target = paths::tilde(&self.workdir);
        if let Some(label) = &self.label {
            target += &format!(" → {}", label.chars().take(50).collect::<String>());
        }
        target
    }

    fn path(&self) -> PathBuf {
        paths::jobs_dir().join(format!("{}.json", self.id))
    }

    fn log_path(&self) -> PathBuf {
        paths::state_dir().join(format!("{}.log", self.id))
    }

    fn save(&self) -> Result<()> {
        fs::create_dir_all(paths::jobs_dir()).map_err(|e| e.to_string())?;
        let tmp = paths::jobs_dir().join(format!(".{}.tmp", self.id));
        let data = serde_json::to_vec_pretty(self).map_err(|e| e.to_string())?;
        fs::write(&tmp, data).map_err(|e| format!("{}: {e}", tmp.display()))?;
        fs::rename(&tmp, self.path()).map_err(|e| e.to_string())
    }

    /// Следующее время после срабатывания; None — задача разовая.
    fn advance(&self, now: i64) -> Option<i64> {
        match self.repeat? {
            Repeat::Daily { hour, minute } => Some(next_daily(hour, minute, Local::now())),
            Repeat::Every { secs } => {
                let mut next = self.next + secs;
                // После долгого сна или выключения не наверстываем пропущенные разы
                if next <= now {
                    next = now + secs;
                }
                Some(next)
            }
        }
    }
}

fn load_jobs() -> Vec<Job> {
    let mut jobs: Vec<Job> = fs::read_dir(paths::jobs_dir())
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
        .filter_map(|e| serde_json::from_slice(&fs::read(e.path()).ok()?).ok())
        .collect();
    jobs.sort_by_key(|j| j.next);
    jobs
}

fn now_ts() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

fn fmt_ts(ts: i64) -> String {
    Local
        .timestamp_opt(ts, 0)
        .single()
        .map(|t| t.format("%Y-%m-%d %H:%M:%S").to_string())
        .unwrap_or_default()
}

fn new_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .subsec_nanos() as u64;
    let mut n = (nanos ^ (std::process::id() as u64 * 7919)) % 1_000_000;
    loop {
        let id = format!("{n:06}");
        if !paths::jobs_dir().join(format!("{id}.json")).exists() {
            return id;
        }
        n = (n + 1) % 1_000_000;
    }
}

// ---------- время ----------

fn next_daily(hour: u32, minute: u32, now: DateTime<Local>) -> i64 {
    let mut day = now.date_naive();
    loop {
        let naive = day.and_hms_opt(hour, minute, 0).unwrap();
        if let Some(time) = Local.from_local_datetime(&naive).earliest()
            && time > now
        {
            return time.timestamp();
        }
        day = day.succ_opt().unwrap();
    }
}

/// "HH:MM" -> (время, Some(час, минута)); "+1h30m" -> (время, None) и длительность.
fn parse_time(spec: &str) -> Result<(i64, Repeat)> {
    let bad = || format!("непонятное время: '{spec}' (ожидается HH:MM или +5m / +2h / +1h30m)");
    if let Some(rest) = spec.strip_prefix('+') {
        let mut total: i64 = 0;
        let mut num = String::new();
        for c in rest.chars() {
            if c.is_ascii_digit() {
                num.push(c);
                continue;
            }
            let n: i64 = num.parse().map_err(|_| bad())?;
            num.clear();
            total += n * match c {
                's' => 1,
                'm' => 60,
                'h' => 3600,
                'd' => 86400,
                _ => return Err(bad()),
            };
        }
        if !num.is_empty() || rest.is_empty() {
            return Err(bad());
        }
        if total <= 0 {
            bail!("промежуток должен быть больше нуля");
        }
        return Ok((now_ts() + total, Repeat::Every { secs: total }));
    }
    let (h, m) = spec.split_once(':').ok_or_else(bad)?;
    if h.is_empty() || h.len() > 2 || m.len() != 2 {
        return Err(bad());
    }
    let hour: u32 = h.parse().map_err(|_| bad())?;
    let minute: u32 = m.parse().map_err(|_| bad())?;
    if hour > 23 || minute > 59 {
        return Err(bad());
    }
    Ok((
        next_daily(hour, minute, Local::now()),
        Repeat::Daily { hour, minute },
    ))
}

// ---------- блокировка и демон ----------

fn lock_path() -> PathBuf {
    paths::state_dir().join("daemon.lock")
}

fn pid_path() -> PathBuf {
    paths::state_dir().join("daemon.pid")
}

fn lock_file() -> Result<File> {
    fs::create_dir_all(paths::state_dir()).map_err(|e| e.to_string())?;
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(lock_path())
        .map_err(|e| e.to_string())
}

fn try_lock(file: &File, block: bool) -> bool {
    if block {
        file.lock_exclusive().is_ok()
    } else {
        file.try_lock_exclusive().is_ok()
    }
}

/// PID работающего демона, если он есть.
fn daemon_pid() -> Option<u32> {
    let lock = lock_file().ok()?;
    if try_lock(&lock, false) {
        return None; // замок свободен — демона нет
    }
    // pid-файл новый, lock-файл — резервный вариант для задач старой версии
    fs::read_to_string(pid_path())
        .or_else(|_| fs::read_to_string(lock_path()))
        .ok()?
        .trim()
        .parse()
        .ok()
}

fn daemon(service: bool) -> Result<()> {
    #[cfg(unix)]
    unsafe {
        libc::signal(libc::SIGHUP, libc::SIG_IGN);
    }
    let lock = lock_file()?;
    if !try_lock(&lock, service) {
        return Ok(()); // уже работает другой демон
    }
    fs::write(pid_path(), std::process::id().to_string()).map_err(|e| e.to_string())?;

    let result = daemon_loop(service);
    let _ = fs::remove_file(pid_path());
    result
}

fn daemon_loop(service: bool) -> Result<()> {
    let running = Arc::new(AtomicUsize::new(0));
    loop {
        let now = now_ts();
        let jobs = load_jobs();
        for job in jobs.iter().filter(|j| j.next <= now) {
            match job.advance(now) {
                Some(next) => {
                    let mut next_job = job.clone();
                    next_job.next = next;
                    if let Err(e) = next_job.save() {
                        eprintln!("claude-at: {e}");
                    }
                }
                None => {
                    let _ = fs::remove_file(job.path());
                }
            }
            let job = job.clone();
            let running = running.clone();
            running.fetch_add(1, Ordering::SeqCst);
            thread::spawn(move || {
                deliver(&job);
                running.fetch_sub(1, Ordering::SeqCst);
            });
        }
        // Без службы демон живёт, только пока есть задачи
        if !service && load_jobs().is_empty() {
            while running.load(Ordering::SeqCst) > 0 {
                thread::sleep(Duration::from_millis(500));
            }
            if load_jobs().is_empty() {
                return Ok(());
            }
        }
        // Короткий шаг по реальному времени, чтобы сон/suspend не сдвигал срабатывание
        thread::sleep(Duration::from_secs(2));
    }
}

/// Запускает отдельный демон, если ни служба, ни другой демон не работают.
fn ensure_daemon() -> Result<()> {
    if daemon_pid().is_some() {
        return Ok(());
    }
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut command = Command::new(exe);
    command
        .arg("daemon")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    platform::detach(&mut command);
    command
        .spawn()
        .map_err(|e| format!("не удалось запустить демон: {e}"))?;
    Ok(())
}

fn stop_daemon() {
    if let Some(pid) = daemon_pid() {
        platform::stop_pid(pid);
        for _ in 0..30 {
            if daemon_pid().is_none() {
                break;
            }
            thread::sleep(Duration::from_millis(100));
        }
    }
}

// ---------- отправка ----------

fn deliver(job: &Job) {
    let search_path = job.env.get("PATH").map(OsStr::new);
    if job.mode == Mode::Keys {
        let _ = platform::send_keys_with_path(&job.text, search_path);
        return;
    }

    let result = provider::run(
        job.provider,
        job.mode,
        &job.text,
        &job.workdir,
        job.session.as_deref(),
        job.model.as_deref(),
        Some(&job.env),
    );
    let reply = match result {
        Ok(result) if job.mode == Mode::Minimum => result.summary(),
        Ok(result) => result.reply,
        Err(e) => format!("не удалось выполнить: {e}"),
    };

    let mut log = format!(
        "### {}  [{}]  {}",
        Local::now().format("%Y-%m-%d %H:%M:%S"),
        job.provider.name(),
        job.workdir.display()
    );
    if let Some(session) = &job.session {
        log += &format!("  session {session}");
    }
    if let Some(model) = &job.model {
        log += &format!("  model {model}");
    }
    log += &format!("\n> {}\n\n{reply}\n\n", job.text);
    if let Ok(mut file) = OpenOptions::new()
        .create(true)
        .append(true)
        .open(job.log_path())
    {
        let _ = file.write_all(log.as_bytes());
    }

    let title = match &job.label {
        Some(label) => format!("{} ответил: {label}", job.provider.name()),
        None => format!("{} ответил", job.provider.name()),
    };
    let body = format!(
        "{}\n{}",
        reply.chars().take(300).collect::<String>(),
        job.log_path().display()
    );
    platform::notify_with_path(&title, &body, search_path);
}

fn minimum_now(provider: Provider, model: Option<&str>) -> Result<()> {
    let dir = paths::default_dir();
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let result = provider::run(
        provider,
        Mode::Minimum,
        provider.minimum_text(),
        &dir,
        None,
        model,
        None,
    )?;
    println!("провайдер: {}", provider.name());
    println!("ответ: {}", result.reply);
    if let Some(usage) = &result.usage {
        println!(
            "токены: вход {} + кэш-запись {} + кэш-чтение {}, выход {}",
            usage.input, usage.cache_write, usage.cache_read, usage.output
        );
        println!("стоимость: ${:.6}", usage.cost);
    } else {
        println!("расход: не удалось определить");
    }
    Ok(())
}

// ---------- служба ----------

fn service_exe() -> Result<PathBuf> {
    #[cfg(unix)]
    {
        let preferred = paths::home().join(".local/bin/claude-at");
        if preferred.is_file() {
            return Ok(preferred);
        }
    }
    std::env::current_exe().map_err(|e| e.to_string())
}

fn service_on() -> Result<()> {
    let exe = service_exe()?;
    stop_daemon();
    service::enable(&exe)
}

fn service_off() -> Result<()> {
    service::disable()?;
    let count = load_jobs().len();
    if count > 0 {
        ensure_daemon()?;
        println!("задач в очереди: {count} — продолжат работать до перезагрузки");
    }
    Ok(())
}

fn service_status() {
    if let Err(e) = service::status() {
        println!("служба:  ошибка: {e}");
    }
    match daemon_pid() {
        Some(pid) => println!("демон:   pid {pid}"),
        None => println!("демон:   не запущен"),
    }
    println!("задач:   {}", load_jobs().len());
}

// ---------- команды ----------

fn service_kind() -> &'static str {
    if cfg!(target_os = "linux") {
        "systemd --user"
    } else if cfg!(target_os = "macos") {
        "launchd"
    } else if cfg!(windows) {
        "планировщик заданий Windows"
    } else {
        "не поддерживается"
    }
}

fn usage() -> String {
    let default_dir = paths::tilde(&paths::default_dir());
    let state_dir = paths::tilde(&paths::state_dir());
    let service_kind = service_kind();
    format!(
        "claude-at — отправляет сообщение Claude Code или OpenCode в заданное время.

Использование:
  claude-at [опции] ВРЕМЯ \"сообщение\"
  claude-at -m [ВРЕМЯ]
  claude-at -l | -c ID | -h
  claude-at service on|off|status

Время:
  HH:MM          в указанное время (24 часа); если оно сегодня уже прошло — завтра
  +N[s|m|h|d]    через промежуток: +30s, +5m, +2h, +1d, можно +1h30m

Куда отправить:
  (по умолчанию) в последний разговор в папке {default_dir}
  -n, --new      в новый разговор в той же папке
  -s, --session  выбрать сессию Claude Code или OpenCode из списка
                 сообщение уйдёт в эту сессию, в папке её проекта
  -k, --keys     напечатать текст и нажать Enter в окне, которое будет в фокусе
  -p, --provider claude|opencode
                 через какой CLI отправлять (по умолчанию claude;
                 можно задать переменной NEMOTE_PROVIDER)
      --model MODEL
                 модель провайдера; для OpenCode — например provider/model

Минимальный запрос:
  -m, --minimum [ВРЕМЯ]
                 claude: сообщение \".\", модель haiku, без инструментов, MCP,
                 скиллов, настроек и размышлений, с коротким системным промптом.
                 opencode: короткий запрос \"hi\", модель по умолчанию или --model,
                 новая архивная сессия.
                 Оба режима выполняются в {default_dir}.
                 Без ВРЕМЕНИ — отправляется сразу и печатает расход токенов.

Повтор:
  -r, --repeat   повторять сообщение, пока задачу не отменят:
                   с HH:MM — каждый день в это время
                   с +N    — каждые N (первый раз через N)

Управление задачами:
  -l, --list       показать ожидающие задачи
  -c, --cancel ID  отменить задачу
  -h, --help       эта справка

Системная служба ({service_kind}):
  service on       автозапуск: задачи выполняются без ручного запуска
  service off      выключить службу; задачи продолжат работать до перезагрузки
  service status   состояние службы и демона

Ответы пишутся в {state_dir}/ID.log, приходит уведомление.
Если компьютер был выключен в момент отправки, разовая задача уйдёт сразу
после запуска службы, а повторяющаяся — один раз и дальше по расписанию.

Примеры:
  claude-at 12:35 \"text\"
  claude-at +5m \"text\"
  claude-at -s +2h \"проверь сборку\"
  claude-at -r 09:00 \"доброе утро, что на сегодня?\"
  claude-at -r -s +30m \"как продвигается?\"
  claude-at -m                 минимальный запрос прямо сейчас
  claude-at -r -m +5h          минимальный запрос каждые 5 часов
  claude-at -p opencode +5m \"text\"
  claude-at -p opencode -r -m +5h
"
    )
}

fn list_jobs() {
    let jobs = load_jobs();
    if jobs.is_empty() {
        println!("нет ожидающих задач");
        return;
    }
    for job in &jobs {
        println!(
            "{}  {}  [{}, {}/{}: {}]  {}",
            job.id,
            fmt_ts(job.next),
            job.schedule(),
            job.provider.name(),
            job.mode.name(),
            job.target(),
            job.text.replace('\n', " ")
        );
    }
}

fn cancel_job(id: &str) -> Result<()> {
    let path = paths::jobs_dir().join(format!("{id}.json"));
    if !path.exists() {
        bail!("задача {id} не найдена");
    }
    fs::remove_file(path).map_err(|e| e.to_string())?;
    println!("отменено: {id}");
    Ok(())
}

fn default_provider() -> Provider {
    for key in ["NEMOTE_PROVIDER", "CLAUDE_AT_PROVIDER"] {
        if let Ok(value) = std::env::var(key) {
            match Provider::from_str(&value) {
                Ok(provider) => return provider,
                Err(e) => eprintln!("claude-at: {key}: {e}"),
            }
        }
    }
    Provider::Claude
}

fn run(args: Vec<String>) -> Result<()> {
    match args.first().map(String::as_str) {
        Some("daemon") => return daemon(args.get(1).is_some_and(|a| a == "--service")),
        Some("__preview") => {
            provider::preview(Path::new(args.get(1).map(String::as_str).unwrap_or("")));
            return Ok(());
        }
        Some("service") => {
            return match args.get(1).map(String::as_str) {
                Some("on") => service_on(),
                Some("off") => service_off(),
                Some("status") | None => {
                    service_status();
                    Ok(())
                }
                Some(other) => bail!("неизвестная команда service {other} (on, off, status)"),
            };
        }
        _ => {}
    }

    let mut mode: Option<Mode> = None;
    let mut repeat = false;
    let mut provider = default_provider();
    let mut model: Option<String> = None;
    let mut set_mode = |new_mode: Mode| -> Result<()> {
        if mode.is_some_and(|old| old != new_mode) {
            bail!("флаги -n, -s, -k и -m нельзя совмещать");
        }
        mode = Some(new_mode);
        Ok(())
    };
    let mut rest = Vec::new();
    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                print!("{}", usage());
                return Ok(());
            }
            "-l" | "--list" => {
                list_jobs();
                return Ok(());
            }
            "-c" | "--cancel" => return cancel_job(&iter.next().ok_or("укажите ID")?),
            "-n" | "--new" => set_mode(Mode::New)?,
            "-k" | "--keys" => set_mode(Mode::Keys)?,
            "-s" | "--session" => set_mode(Mode::Resume)?,
            "-m" | "--minimum" => set_mode(Mode::Minimum)?,
            "-r" | "--repeat" => repeat = true,
            "-p" | "--provider" => {
                let value = iter
                    .next()
                    .ok_or("укажите провайдера: claude или opencode")?;
                provider = Provider::from_str(&value)?;
            }
            "--model" => {
                let value = iter.next().ok_or("укажите модель")?;
                if value.trim().is_empty() {
                    bail!("пустая модель");
                }
                model = Some(value);
            }
            "--" => {
                rest.extend(iter);
                break;
            }
            value if value.starts_with('-') && value.len() > 1 => {
                bail!("неизвестная опция {value} (справка: claude-at -h)")
            }
            _ => {
                rest.push(arg);
                rest.extend(iter);
                break;
            }
        }
    }
    let mode = mode.unwrap_or(Mode::Continue);

    let (when, text) = if mode == Mode::Minimum {
        match rest.as_slice() {
            [] if repeat => bail!("для -r -m укажите время"),
            [] => return minimum_now(provider, model.as_deref()),
            [when] => (when.clone(), provider.minimum_text().to_string()),
            _ => bail!("-m не принимает текст сообщения"),
        }
    } else {
        match rest.as_slice() {
            [when, text] => (when.clone(), text.clone()),
            _ => {
                eprint!("{}", usage());
                std::process::exit(1);
            }
        }
    };
    if text.is_empty() {
        bail!("пустое сообщение");
    }
    if mode == Mode::Keys {
        platform::check_send_keys()?;
    }
    let (next, repeat_kind) = parse_time(&when)?;

    let (workdir, session, label) = if mode == Mode::Resume {
        let selected = provider::pick_session(provider)?;
        if !selected.cwd.is_dir() {
            bail!("папки проекта больше нет: {}", selected.cwd.display());
        }
        (selected.cwd, Some(selected.id), Some(selected.title))
    } else {
        let dir = paths::default_dir();
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        (dir, None, None)
    };

    let env = CAPTURED_ENV
        .iter()
        .filter_map(|key| Some((key.to_string(), std::env::var(key).ok()?)))
        .collect();
    let job = Job {
        id: new_id(),
        text,
        mode,
        workdir,
        session,
        label,
        next,
        repeat: repeat.then_some(repeat_kind),
        when,
        env,
        provider,
        model,
    };
    job.save()?;
    ensure_daemon()?;

    println!(
        "[{}] {} ({}, {}/{}): {}",
        job.id,
        fmt_ts(job.next),
        job.schedule(),
        job.provider.name(),
        job.mode.name(),
        job.text
    );
    println!("куда: {}", job.target());
    if repeat {
        println!("отменить: claude-at -c {}", job.id);
    }
    if mode != Mode::Keys {
        println!("ответ: {}", job.log_path().display());
    }
    Ok(())
}

fn main() -> ExitCode {
    match run(std::env::args().skip(1).collect()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("claude-at: {e}");
            ExitCode::FAILURE
        }
    }
}

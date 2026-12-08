//! claude-at — отправляет сообщение Claude Code в заданное время (разово или по повтору).
//!
//! Задачи хранятся файлами в ~/.local/state/claude-at/jobs. Выполняет их фоновый
//! процесс `claude-at daemon`: либо systemd-служба (переживает перезагрузку),
//! либо отдельный процесс, который CLI запускает сам, когда служба выключена.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chrono::{DateTime, Local, TimeZone};
use serde::{Deserialize, Serialize};
use serde_json::Value;

const UNIT_NAME: &str = "claude-at.service";
/// Переменные окружения, которые задача запоминает при создании: нужны демону,
/// чтобы найти claude, показать уведомление и печатать в окно (wtype).
const CAPTURED_ENV: &[&str] = &[
    "PATH",
    "HOME",
    "WAYLAND_DISPLAY",
    "DISPLAY",
    "DBUS_SESSION_BUS_ADDRESS",
    "XDG_RUNTIME_DIR",
    "CLAUDE_CONFIG_DIR",
];
/// Самый дешёвый запрос: короткий системный промпт вместо стандартного,
/// без инструментов/MCP/скиллов/настроек, haiku без размышлений, без сохранения.
const MIN_TEXT: &str = ".";
const MIN_FLAGS: &[&str] = &[
    "-p",
    "--no-session-persistence",
    "--output-format",
    "json",
    "--model",
    "haiku",
    "--effort",
    "low",
    "--tools",
    "",
    "--strict-mcp-config",
    "--disable-slash-commands",
    "--setting-sources",
    "",
    "--system-prompt",
    "Reply with one character.",
];

type Result<T> = std::result::Result<T, String>;

macro_rules! bail {
    ($($arg:tt)*) => { return Err(format!($($arg)*)) };
}

// ---------- пути ----------

fn home() -> PathBuf {
    PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| "/".into()))
}

fn state_dir() -> PathBuf {
    std::env::var("XDG_STATE_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|_| home().join(".local/state"))
        .join("claude-at")
}

fn jobs_dir() -> PathBuf {
    state_dir().join("jobs")
}

fn default_dir() -> PathBuf {
    std::env::var("CLAUDE_AT_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| home().join("code/claude-at/temp"))
}

fn projects_dir() -> PathBuf {
    std::env::var("CLAUDE_CONFIG_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| home().join(".claude"))
        .join("projects")
}

fn unit_path() -> PathBuf {
    std::env::var("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|_| home().join(".config"))
        .join("systemd/user")
        .join(UNIT_NAME)
}

fn tilde(p: &Path) -> String {
    let s = p.display().to_string();
    let h = home().display().to_string();
    match s.strip_prefix(&h) {
        Some(rest) => format!("~{rest}"),
        None => s,
    }
}

// ---------- задачи ----------

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Debug)]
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
}

impl Job {
    fn schedule(&self) -> String {
        match self.repeat {
            None => "разово".into(),
            Some(Repeat::Daily { .. }) => format!("каждый день в {}", self.when),
            Some(Repeat::Every { .. }) => format!("каждые {}", self.when.trim_start_matches('+')),
        }
    }

    fn target(&self) -> String {
        let mut s = tilde(&self.workdir);
        if let Some(l) = &self.label {
            s += &format!(" → {}", l.chars().take(50).collect::<String>());
        }
        s
    }

    fn path(&self) -> PathBuf {
        jobs_dir().join(format!("{}.json", self.id))
    }

    fn log_path(&self) -> PathBuf {
        state_dir().join(format!("{}.log", self.id))
    }

    fn save(&self) -> Result<()> {
        fs::create_dir_all(jobs_dir()).map_err(|e| e.to_string())?;
        let tmp = jobs_dir().join(format!(".{}.tmp", self.id));
        let data = serde_json::to_vec_pretty(self).map_err(|e| e.to_string())?;
        fs::write(&tmp, data).map_err(|e| format!("{}: {e}", tmp.display()))?;
        fs::rename(&tmp, self.path()).map_err(|e| e.to_string())
    }

    /// Следующее время после срабатывания; None — задача разовая
    fn advance(&self, now: i64) -> Option<i64> {
        match self.repeat? {
            Repeat::Daily { hour, minute } => Some(next_daily(hour, minute, Local::now())),
            Repeat::Every { secs } => {
                let mut t = self.next + secs;
                // После долгого сна или выключения не наверстываем пропущенные разы
                if t <= now {
                    t = now + secs;
                }
                Some(t)
            }
        }
    }
}

fn load_jobs() -> Vec<Job> {
    let mut jobs: Vec<Job> = fs::read_dir(jobs_dir())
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
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() as i64
}

fn fmt_ts(ts: i64) -> String {
    Local
        .timestamp_opt(ts, 0)
        .single()
        .map(|t| t.format("%Y-%m-%d %H:%M:%S").to_string())
        .unwrap_or_default()
}

fn new_id() -> String {
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().subsec_nanos() as u64;
    let mut n = (nanos ^ std::process::id() as u64 * 7919) % 1_000_000;
    loop {
        let id = format!("{n:06}");
        if !jobs_dir().join(format!("{id}.json")).exists() {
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
        if let Some(t) = Local.from_local_datetime(&naive).earliest()
            && t > now
        {
            return t.timestamp();
        }
        day = day.succ_opt().unwrap();
    }
}

/// "HH:MM" -> (время, Some(час, минута)); "+1h30m" -> (время, None) и длительность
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
    Ok((next_daily(hour, minute, Local::now()), Repeat::Daily { hour, minute }))
}

fn ago(ts: i64) -> String {
    let d = now_ts() - ts;
    if d < 3600 {
        format!("{}m ago", d / 60)
    } else if d < 86400 {
        format!("{}h ago", d / 3600)
    } else {
        format!("{}d ago", d / 86400)
    }
}

// ---------- сессии Claude Code ----------

struct Session {
    mtime: i64,
    file: PathBuf,
    id: String,
    cwd: PathBuf,
    title: String,
}

fn read_session(file: &Path) -> Option<Session> {
    let mtime = fs::metadata(file)
        .ok()?
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_secs() as i64;
    let (mut id, mut cwd) = (None::<String>, None::<String>);
    let (mut custom, mut name, mut ai, mut first) = (None, None, None, None::<String>);
    let mut prompts = 0;
    for line in BufReader::new(File::open(file).ok()?).lines().map_while(|l| l.ok()) {
        let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
        let s = |k: &str| v.get(k).and_then(Value::as_str).map(String::from);
        if id.is_none() {
            id = s("sessionId");
        }
        if cwd.is_none() {
            cwd = s("cwd");
        }
        match v.get("type").and_then(Value::as_str) {
            Some("custom-title") => custom = s("customTitle").or_else(|| s("title")),
            Some("agent-name") => name = s("agentName"),
            Some("ai-title") => ai = s("aiTitle"),
            Some("user") => {
                let flag = |k: &str| v.get(k).and_then(Value::as_bool).unwrap_or(false);
                if flag("isMeta") || flag("isSidechain") {
                    continue;
                }
                if let Some(text) = v.pointer("/message/content").and_then(Value::as_str)
                    && !text.starts_with('<')
                {
                    prompts += 1;
                    first.get_or_insert_with(|| text.to_string());
                }
            }
            _ => {}
        }
    }
    if prompts == 0 {
        return None;
    }
    let title = custom.or(name).or(ai).or(first)?;
    let title: String = title.split_whitespace().collect::<Vec<_>>().join(" ");
    Some(Session {
        mtime,
        file: file.to_path_buf(),
        id: id?,
        cwd: PathBuf::from(cwd?),
        title: title.chars().take(100).collect(),
    })
}

fn list_sessions() -> Vec<Session> {
    let mut out: Vec<Session> = fs::read_dir(projects_dir())
        .into_iter()
        .flatten()
        .flatten()
        .flat_map(|d| fs::read_dir(d.path()).into_iter().flatten().flatten())
        .filter(|f| f.path().extension().is_some_and(|x| x == "jsonl"))
        .filter_map(|f| read_session(&f.path()))
        .collect();
    out.sort_by_key(|s| std::cmp::Reverse(s.mtime));
    out
}

/// Последние сообщения сессии — для превью в fzf
fn preview(file: &Path) {
    let Ok(f) = File::open(file) else { return };
    let mut lines = Vec::new();
    for line in BufReader::new(f).lines().map_while(|l| l.ok()) {
        let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
        let kind = v.get("type").and_then(Value::as_str).unwrap_or("");
        let flag = |k: &str| v.get(k).and_then(Value::as_bool).unwrap_or(false);
        if !(kind == "user" || kind == "assistant") || flag("isMeta") || flag("isSidechain") {
            continue;
        }
        let text = match v.pointer("/message/content") {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Array(parts)) => parts
                .iter()
                .filter(|p| p.get("type").and_then(Value::as_str) == Some("text"))
                .filter_map(|p| p.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join(" "),
            _ => continue,
        };
        if text.trim().is_empty() {
            continue;
        }
        let mark = if kind == "user" { "▶ " } else { "  " };
        lines.push(format!("{mark}{}", text.chars().take(400).collect::<String>()));
    }
    let start = lines.len().saturating_sub(30);
    for l in &lines[start..] {
        println!("{l}");
    }
}

fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// Интерактивный выбор сессии, как /resume
fn pick_session() -> Result<Session> {
    let mut sessions = list_sessions();
    if sessions.is_empty() {
        bail!("сессий Claude Code не найдено в {}", projects_dir().display());
    }
    let display: Vec<String> = sessions
        .iter()
        .map(|s| format!("{:<8} │ {:<28} │ {}", ago(s.mtime), tilde(&s.cwd), s.title))
        .collect();

    let idx = if which("fzf") {
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let input: String = sessions
            .iter()
            .zip(&display)
            .enumerate()
            .map(|(i, (s, d))| format!("{i}\t{}\t{d}\n", s.file.display()))
            .collect();
        let mut child = Command::new("fzf")
            .args([
                "--delimiter=\t",
                "--with-nth=3",
                "--prompt=Сессия> ",
                "--header=Выбери сессию Claude Code (Enter — выбрать, Esc — отмена)",
                "--height=80%",
                "--layout=reverse",
                "--preview-window=down:50%:wrap",
            ])
            .arg(format!("--preview={} __preview {{2}}", shell_quote(&exe.display().to_string())))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .map_err(|e| format!("fzf: {e}"))?;
        child.stdin.take().unwrap().write_all(input.as_bytes()).map_err(|e| e.to_string())?;
        let out = child.wait_with_output().map_err(|e| e.to_string())?;
        if !out.status.success() {
            bail!("отменено");
        }
        let line = String::from_utf8_lossy(&out.stdout);
        line.split('\t').next().and_then(|i| i.trim().parse().ok()).ok_or("отменено")?
    } else {
        for (i, d) in display.iter().enumerate() {
            eprintln!("{:3}) {d}", i + 1);
        }
        eprint!("Номер сессии: ");
        let mut answer = String::new();
        BufReader::new(File::open("/dev/tty").map_err(|e| e.to_string())?)
            .read_line(&mut answer)
            .map_err(|e| e.to_string())?;
        match answer.trim().parse::<usize>() {
            Ok(n) if (1..=sessions.len()).contains(&n) => n - 1,
            _ => bail!("неверный номер"),
        }
    };
    Ok(sessions.swap_remove(idx))
}

fn which(cmd: &str) -> bool {
    std::env::var_os("PATH")
        .is_some_and(|p| std::env::split_paths(&p).any(|d| d.join(cmd).is_file()))
}

// ---------- отправка ----------

fn deliver(job: &Job) {
    let env = |c: &mut Command| {
        c.env_clear().envs(&job.env).stdin(Stdio::null());
    };
    if job.mode == Mode::Keys {
        let mut c = Command::new("wtype");
        env(&mut c);
        let _ = c.args(["--", &job.text]).status();
        thread::sleep(Duration::from_millis(300));
        let mut c = Command::new("wtype");
        env(&mut c);
        let _ = c.args(["-k", "Return"]).status();
        return;
    }

    let mut args: Vec<String> = match job.mode {
        Mode::Continue => vec!["-c".into(), "-p".into()],
        Mode::New => vec!["-p".into()],
        Mode::Resume => vec!["-p".into(), "--resume".into(), job.session.clone().unwrap_or_default()],
        Mode::Minimum => MIN_FLAGS.iter().map(|s| s.to_string()).collect(),
        Mode::Keys => unreachable!(),
    };
    args.extend(["--".into(), job.text.clone()]);

    let mut c = Command::new("claude");
    env(&mut c);
    c.args(&args).current_dir(&job.workdir);
    if job.mode == Mode::Minimum {
        c.env("MAX_THINKING_TOKENS", "0");
    }
    let reply = match c.output() {
        Ok(out) => {
            let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            let text = if job.mode == Mode::Minimum {
                summarize_minimum(&stdout).unwrap_or(stdout)
            } else {
                stdout
            };
            if stderr.is_empty() { text } else { format!("{text}\n{stderr}") }
        }
        Err(e) => format!("не удалось запустить claude: {e}"),
    };

    let mut log = format!(
        "### {}  [{}]",
        Local::now().format("%Y-%m-%d %H:%M:%S"),
        job.workdir.display()
    );
    if let Some(s) = &job.session {
        log += &format!("  session {s}");
    }
    log += &format!("\n> {}\n\n{reply}\n\n", job.text);
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(job.log_path()) {
        let _ = f.write_all(log.as_bytes());
    }

    let title = match &job.label {
        Some(l) => format!("Claude ответил: {l}"),
        None => "Claude ответил".into(),
    };
    let body = format!("{}\n{}", reply.chars().take(300).collect::<String>(), job.log_path().display());
    let mut c = Command::new("notify-send");
    env(&mut c);
    let _ = c.args([title, body]).stdout(Stdio::null()).stderr(Stdio::null()).status();
}

struct MinimumUsage {
    result: String,
    input: i64,
    cache_write: i64,
    cache_read: i64,
    output: i64,
    cost: f64,
}

fn parse_minimum(json: &str) -> Option<MinimumUsage> {
    let v: Value = serde_json::from_str(json).ok()?;
    let n = |k: &str| v.pointer(&format!("/usage/{k}")).and_then(Value::as_i64).unwrap_or(0);
    Some(MinimumUsage {
        result: v.get("result")?.as_str()?.to_string(),
        input: n("input_tokens"),
        cache_write: n("cache_creation_input_tokens"),
        cache_read: n("cache_read_input_tokens"),
        output: n("output_tokens"),
        cost: v.get("total_cost_usd").and_then(Value::as_f64).unwrap_or(0.0),
    })
}

fn summarize_minimum(json: &str) -> Option<String> {
    let u = parse_minimum(json)?;
    Some(format!(
        "{}  [вход {}, выход {}, ${:.6}]",
        u.result,
        u.input + u.cache_write + u.cache_read,
        u.output,
        u.cost
    ))
}

// ---------- демон ----------

fn lock_file() -> Result<File> {
    fs::create_dir_all(state_dir()).map_err(|e| e.to_string())?;
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(state_dir().join("daemon.lock"))
        .map_err(|e| e.to_string())
}

fn try_lock(f: &File, block: bool) -> bool {
    let op = libc::LOCK_EX | if block { 0 } else { libc::LOCK_NB };
    unsafe { libc::flock(f.as_raw_fd(), op) == 0 }
}

/// PID работающего демона, если он есть
fn daemon_pid() -> Option<i32> {
    let mut f = lock_file().ok()?;
    if try_lock(&f, false) {
        return None; // замок свободен — демона нет (замок снимется при закрытии файла)
    }
    let mut s = String::new();
    f.read_to_string(&mut s).ok()?;
    s.trim().parse().ok()
}

fn daemon(service: bool) -> Result<()> {
    unsafe { libc::signal(libc::SIGHUP, libc::SIG_IGN) };
    let mut lock = lock_file()?;
    if !try_lock(&lock, service) {
        return Ok(()); // уже работает другой демон
    }
    lock.set_len(0).map_err(|e| e.to_string())?;
    write!(lock, "{}", std::process::id()).map_err(|e| e.to_string())?;
    lock.flush().map_err(|e| e.to_string())?;

    let running = Arc::new(AtomicUsize::new(0));
    loop {
        let now = now_ts();
        let jobs = load_jobs();
        for job in jobs.iter().filter(|j| j.next <= now) {
            match job.advance(now) {
                Some(next) => {
                    let mut j = job.clone();
                    j.next = next;
                    if let Err(e) = j.save() {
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

/// Запускает отдельный демон, если ни служба, ни другой демон не работают
fn ensure_daemon() -> Result<()> {
    if daemon_pid().is_some() {
        return Ok(());
    }
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut c = Command::new(exe);
    c.arg("daemon").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    unsafe {
        c.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    c.spawn().map_err(|e| format!("не удалось запустить демон: {e}"))?;
    Ok(())
}

// ---------- служба systemd ----------

fn systemctl(args: &[&str]) -> Result<String> {
    let out = Command::new("systemctl")
        .arg("--user")
        .args(args)
        .output()
        .map_err(|e| format!("systemctl: {e}"))?;
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if out.status.success() {
        Ok(text)
    } else {
        Err(format!(
            "systemctl --user {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

fn service_enabled() -> bool {
    systemctl(&["is-enabled", UNIT_NAME]).is_ok_and(|s| s == "enabled")
}

fn service_active() -> bool {
    systemctl(&["is-active", UNIT_NAME]).is_ok_and(|s| s == "active")
}

fn linger_enabled() -> bool {
    let user = std::env::var("USER").unwrap_or_default();
    Command::new("loginctl")
        .args(["show-user", &user, "-p", "Linger", "--value"])
        .output()
        .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).trim() == "yes")
}

fn loginctl_linger(enable: bool) -> Result<()> {
    let user = std::env::var("USER").unwrap_or_default();
    let verb = if enable { "enable-linger" } else { "disable-linger" };
    let st = Command::new("loginctl").args([verb, &user]).status().map_err(|e| e.to_string())?;
    if st.success() { Ok(()) } else { Err(format!("loginctl {verb} завершился с ошибкой")) }
}

/// Отметка, что linger включили мы — тогда при выключении службы мы же его и снимем
fn linger_marker() -> PathBuf {
    state_dir().join("linger-by-claude-at")
}

fn service_on() -> Result<()> {
    let exe = home().join(".local/bin/claude-at");
    let exe = if exe.is_file() { exe } else { std::env::current_exe().map_err(|e| e.to_string())? };
    let unit = format!(
        "[Unit]\n\
         Description=claude-at: отложенные сообщения Claude Code\n\
         \n\
         [Service]\n\
         Type=simple\n\
         ExecStart={} daemon --service\n\
         Restart=on-failure\n\
         RestartSec=5\n\
         \n\
         [Install]\n\
         WantedBy=default.target\n",
        exe.display()
    );
    let path = unit_path();
    fs::create_dir_all(path.parent().unwrap()).map_err(|e| e.to_string())?;
    fs::write(&path, unit).map_err(|e| format!("{}: {e}", path.display()))?;
    systemctl(&["daemon-reload"])?;

    // Отдельный демон держит замок — передаём задачи службе
    if let Some(pid) = daemon_pid()
        && !service_active()
    {
        unsafe { libc::kill(pid, libc::SIGTERM) };
        thread::sleep(Duration::from_millis(500));
    }
    systemctl(&["enable", "--now", UNIT_NAME])?;

    if !linger_enabled() {
        loginctl_linger(true)?;
        let _ = fs::write(linger_marker(), "");
    }
    println!("служба включена: задачи выполняются в фоне и переживают перезагрузку");
    println!("(работает и без входа в систему; уведомления и -k — только когда ты залогинен)");
    Ok(())
}

fn service_off() -> Result<()> {
    if unit_path().exists() {
        systemctl(&["disable", "--now", UNIT_NAME])?;
        fs::remove_file(unit_path()).map_err(|e| e.to_string())?;
        systemctl(&["daemon-reload"])?;
    }
    if linger_marker().exists() {
        loginctl_linger(false)?;
        let _ = fs::remove_file(linger_marker());
    }
    println!("служба выключена");
    let n = load_jobs().len();
    if n > 0 {
        ensure_daemon()?;
        println!("задач в очереди: {n} — продолжат работать до перезагрузки");
    }
    Ok(())
}

fn service_status() {
    let state = if service_enabled() {
        if service_active() { "включена, работает" } else { "включена, но не работает" }
    } else {
        "выключена"
    };
    println!("служба:  {state}");
    println!("linger:  {}", if linger_enabled() { "да (стартует при загрузке)" } else { "нет" });
    match daemon_pid() {
        Some(pid) => println!("демон:   pid {pid}"),
        None => println!("демон:   не запущен"),
    }
    println!("задач:   {}", load_jobs().len());
}

// ---------- команды ----------

fn usage() -> String {
    let dd = tilde(&default_dir());
    let sd = tilde(&state_dir());
    format!(
        "claude-at — отправляет сообщение Claude Code в заданное время.

Использование:
  claude-at [опции] ВРЕМЯ \"сообщение\"
  claude-at -m [ВРЕМЯ]
  claude-at -l | -c ID | -h
  claude-at service on|off|status

Время:
  HH:MM          в указанное время (24 часа); если оно сегодня уже прошло — завтра
  +N[s|m|h|d]    через промежуток: +30s, +5m, +2h, +1d, можно +1h30m

Куда отправить:
  (по умолчанию) в последний разговор в папке {dd}
  -n, --new      в новый разговор в той же папке
  -s, --session  выбрать сессию Claude Code из списка (как /resume):
                 сообщение уйдёт в эту сессию, в папке её проекта
  -k, --keys     напечатать текст и нажать Enter в окне, которое будет в фокусе (wtype)

Минимальный запрос:
  -m, --minimum [ВРЕМЯ]
                 самый дешёвый запрос к Claude (~550 токенов входа из кэша, 3 выхода):
                 сообщение \".\", модель haiku, без инструментов, MCP, скиллов,
                 настроек и размышлений, с коротким системным промптом.
                 Выполняется в {dd}, в разговор не сохраняется.
                 Без ВРЕМЕНИ — отправляется сразу и печатает расход токенов.

Повтор:
  -r, --repeat   повторять сообщение, пока задачу не отменят:
                   с HH:MM — каждый день в это время
                   с +N    — каждые N (первый раз через N)

Управление задачами:
  -l, --list       показать ожидающие задачи
  -c, --cancel ID  отменить задачу
  -h, --help       эта справка

Системная служба (systemd --user):
  service on       задачи выполняет служба: переживают перезагрузку,
                   работают даже без входа в систему (включает linger)
  service off      выключить службу; задачи продолжат работать до перезагрузки
  service status   состояние службы и демона

Ответы Claude пишутся в {sd}/ID.log, приходит уведомление.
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
"
    )
}

fn list_jobs() {
    let jobs = load_jobs();
    if jobs.is_empty() {
        println!("нет ожидающих задач");
    }
    for j in &jobs {
        println!(
            "{}  {}  [{}, {}: {}]  {}",
            j.id,
            fmt_ts(j.next),
            j.schedule(),
            j.mode.name(),
            j.target(),
            j.text.replace('\n', " ")
        );
    }
    if !jobs.is_empty() && !service_active() {
        println!("(служба выключена — задачи не переживут перезагрузку; claude-at service on)");
    }
}

fn cancel_job(id: &str) -> Result<()> {
    let path = jobs_dir().join(format!("{id}.json"));
    if !path.exists() {
        bail!("задача {id} не найдена");
    }
    fs::remove_file(path).map_err(|e| e.to_string())?;
    println!("отменено: {id}");
    Ok(())
}

fn minimum_now() -> Result<()> {
    let dir = default_dir();
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let out = Command::new("claude")
        .args(MIN_FLAGS)
        .args(["--", MIN_TEXT])
        .env("MAX_THINKING_TOKENS", "0")
        .current_dir(&dir)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("не удалось запустить claude: {e}"))?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let Some(u) = parse_minimum(&stdout) else {
        bail!("неожиданный ответ claude:\n{stdout}{}", String::from_utf8_lossy(&out.stderr));
    };
    println!("ответ: {}", u.result);
    println!(
        "токены: вход {} + кэш-запись {} + кэш-чтение {}, выход {}",
        u.input, u.cache_write, u.cache_read, u.output
    );
    println!("стоимость: ${:.6}", u.cost);
    Ok(())
}

fn run(args: Vec<String>) -> Result<()> {
    match args.first().map(String::as_str) {
        Some("daemon") => return daemon(args.get(1).is_some_and(|a| a == "--service")),
        Some("__preview") => {
            preview(Path::new(args.get(1).map(String::as_str).unwrap_or("")));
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
                Some(x) => bail!("неизвестная команда service {x} (on, off, status)"),
            };
        }
        _ => {}
    }

    let mut mode: Option<Mode> = None;
    let mut repeat = false;
    let mut set_mode = |m: Mode| -> Result<()> {
        if mode.is_some_and(|old| old != m) {
            bail!("флаги -n, -s, -k и -m нельзя совмещать");
        }
        mode = Some(m);
        Ok(())
    };
    let mut rest = Vec::new();
    let mut it = args.into_iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "-h" | "--help" => {
                print!("{}", usage());
                return Ok(());
            }
            "-l" | "--list" => {
                list_jobs();
                return Ok(());
            }
            "-c" | "--cancel" => return cancel_job(&it.next().ok_or("укажите ID")?),
            "-n" | "--new" => set_mode(Mode::New)?,
            "-k" | "--keys" => set_mode(Mode::Keys)?,
            "-s" | "--session" => set_mode(Mode::Resume)?,
            "-m" | "--minimum" => set_mode(Mode::Minimum)?,
            "-r" | "--repeat" => repeat = true,
            "--" => {
                rest.extend(it);
                break;
            }
            s if s.starts_with('-') && s.len() > 1 => {
                bail!("неизвестная опция {s} (справка: claude-at -h)")
            }
            _ => {
                rest.push(a);
                rest.extend(it);
                break;
            }
        }
    }
    let mode = mode.unwrap_or(Mode::Continue);

    let (when, text) = if mode == Mode::Minimum {
        match rest.as_slice() {
            [] if repeat => bail!("для -r -m укажите время"),
            [] => return minimum_now(),
            [w] => (w.clone(), MIN_TEXT.to_string()),
            _ => bail!("-m не принимает текст сообщения"),
        }
    } else {
        match rest.as_slice() {
            [w, t] => (w.clone(), t.clone()),
            _ => {
                eprint!("{}", usage());
                std::process::exit(1);
            }
        }
    };
    if text.is_empty() {
        bail!("пустое сообщение");
    }
    if mode == Mode::Keys && !which("wtype") {
        bail!("для -k нужен wtype");
    }
    let (next, repeat_kind) = parse_time(&when)?; // проверяем время до выбора сессии

    let (workdir, session, label) = if mode == Mode::Resume {
        let s = pick_session()?;
        if !s.cwd.is_dir() {
            bail!("папки проекта больше нет: {}", s.cwd.display());
        }
        (s.cwd, Some(s.id), Some(s.title))
    } else {
        let dir = default_dir();
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        (dir, None, None)
    };

    let env = CAPTURED_ENV
        .iter()
        .filter_map(|k| Some((k.to_string(), std::env::var(k).ok()?)))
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
    };
    job.save()?;
    ensure_daemon()?;

    println!(
        "[{}] {} ({}, {}): {}",
        job.id,
        fmt_ts(job.next),
        job.schedule(),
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

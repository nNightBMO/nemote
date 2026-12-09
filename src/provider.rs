//! Провайдеры Claude Code и OpenCode: поиск сессий, запуск запросов и разбор ответа.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs::{self, File};
#[cfg(unix)]
use std::io::Write;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::str::FromStr;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{Mode, paths, platform};

pub const MIN_TEXT: &str = ".";
pub const OPENCODE_MIN_TEXT: &str = "hi";

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug, Default)]
#[serde(rename_all = "lowercase")]
pub enum Provider {
    #[default]
    Claude,
    Opencode,
}

impl Provider {
    pub fn name(self) -> &'static str {
        match self {
            Provider::Claude => "claude",
            Provider::Opencode => "opencode",
        }
    }

    pub fn program(self) -> &'static str {
        match self {
            Provider::Claude => "claude",
            Provider::Opencode => "opencode",
        }
    }

    pub fn minimum_text(self) -> &'static str {
        match self {
            Provider::Claude => MIN_TEXT,
            Provider::Opencode => OPENCODE_MIN_TEXT,
        }
    }

    pub fn sessions(self) -> Result<Vec<Session>, String> {
        match self {
            Provider::Claude => Ok(claude_sessions()),
            Provider::Opencode => opencode_sessions(),
        }
    }
}

impl FromStr for Provider {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.trim().to_ascii_lowercase().as_str() {
            "claude" | "claude-code" | "claude_code" => Ok(Provider::Claude),
            "opencode" | "open-code" | "open_code" => Ok(Provider::Opencode),
            _ => Err(format!(
                "неизвестный провайдер '{value}' (ожидается claude или opencode)"
            )),
        }
    }
}

pub struct Session {
    pub mtime: i64,
    #[cfg_attr(windows, allow(dead_code))]
    pub file: Option<PathBuf>,
    pub id: String,
    pub cwd: PathBuf,
    pub title: String,
}

pub struct Usage {
    pub input: i64,
    pub cache_write: i64,
    pub cache_read: i64,
    pub output: i64,
    pub cost: f64,
}

pub struct RunResult {
    pub reply: String,
    pub usage: Option<Usage>,
}

impl RunResult {
    pub fn summary(&self) -> String {
        match &self.usage {
            Some(u) => format!(
                "{}  [вход {}, выход {}, ${:.6}]",
                self.reply,
                u.input + u.cache_write + u.cache_read,
                u.output,
                u.cost
            ),
            None => self.reply.clone(),
        }
    }
}

/// Запускает один запрос через выбранный CLI. `env = None` означает
/// унаследовать текущее окружение; для задач окружение сохраняется в Job.
pub fn run(
    provider: Provider,
    mode: Mode,
    text: &str,
    workdir: &Path,
    session: Option<&str>,
    model: Option<&str>,
    env: Option<&BTreeMap<String, String>>,
) -> Result<RunResult, String> {
    if mode == Mode::Keys {
        return Err("режим -k не запускает провайдера".into());
    }

    let search_path = env.and_then(|env| env.get("PATH")).map(OsStr::new);
    let mut command = platform::command_in(provider.program(), search_path)?;
    let args = match provider {
        Provider::Claude => claude_args(mode, text, session, model),
        Provider::Opencode => opencode_args(mode, text, session, model),
    };

    if let Some(env) = env {
        // Не очищаем окружение целиком: в Windows дочернему процессу нужны
        // системные переменные вроде SystemRoot. Сохранённые значения задач
        // перекрывают унаследованные.
        command.envs(env);
    }
    command
        .args(&args)
        .current_dir(workdir)
        .stdin(Stdio::null());
    if provider == Provider::Opencode {
        // OpenCode (Node) на Unix может брать проект из PWD, а не из cwd процесса.
        command.env("PWD", workdir);
    }
    if provider == Provider::Claude && mode == Mode::Minimum {
        command.env("MAX_THINKING_TOKENS", "0");
    }

    let output = command
        .output()
        .map_err(|e| format!("не удалось запустить {}: {e}", provider.program()))?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();

    let mut result = match (provider, mode) {
        (Provider::Claude, Mode::Minimum) => parse_claude_minimum(&stdout)?,
        (Provider::Claude, _) => RunResult {
            reply: stdout.trim().to_string(),
            usage: None,
        },
        (Provider::Opencode, _) => parse_opencode(&stdout),
    };

    if !stderr.is_empty() {
        result.reply = if result.reply.is_empty() {
            stderr
        } else {
            format!("{}\n{stderr}", result.reply.trim_end())
        };
    }
    if !output.status.success() && result.reply.trim().is_empty() {
        return Err(format!(
            "{} завершился с кодом {}",
            provider.program(),
            output.status
        ));
    }
    Ok(result)
}

fn claude_args(mode: Mode, text: &str, session: Option<&str>, model: Option<&str>) -> Vec<String> {
    let mut args = if mode == Mode::Minimum {
        let mut args = vec![
            "-p".to_string(),
            "--no-session-persistence".to_string(),
            "--output-format".to_string(),
            "json".to_string(),
            "--model".to_string(),
            model.unwrap_or("haiku").to_string(),
            "--effort".to_string(),
            "low".to_string(),
            "--tools".to_string(),
            String::new(),
            "--strict-mcp-config".to_string(),
            "--disable-slash-commands".to_string(),
            "--setting-sources".to_string(),
            String::new(),
            "--system-prompt".to_string(),
            "Reply with one character.".to_string(),
        ];
        args.push("--".to_string());
        return with_text(args, text);
    } else {
        match mode {
            Mode::Continue => vec!["-c".into(), "-p".into()],
            Mode::New => vec!["-p".into()],
            Mode::Resume => vec![
                "-p".into(),
                "--resume".into(),
                session.unwrap_or_default().to_string(),
            ],
            Mode::Keys | Mode::Minimum => unreachable!(),
        }
    };
    if let Some(model) = model {
        args.extend(["--model".into(), model.to_string()]);
    }
    args.push("--".into());
    with_text(args, text)
}

fn opencode_args(
    mode: Mode,
    text: &str,
    session: Option<&str>,
    model: Option<&str>,
) -> Vec<String> {
    let mut args = vec![
        "run".to_string(),
        "--format".to_string(),
        "json".to_string(),
    ];
    match mode {
        Mode::Continue => args.push("--continue".into()),
        Mode::New => {}
        Mode::Resume => {
            args.push("--session".into());
            args.push(session.unwrap_or_default().to_string());
        }
        Mode::Minimum => args.push("--archived".into()),
        Mode::Keys => unreachable!(),
    }
    if let Some(model) = model {
        args.extend(["--model".into(), model.to_string()]);
    }
    args.push("--".into());
    with_text(args, text)
}

fn with_text(mut args: Vec<String>, text: &str) -> Vec<String> {
    args.push(text.to_string());
    args
}

fn parse_claude_minimum(stdout: &str) -> Result<RunResult, String> {
    let value: Value = serde_json::from_str(stdout.trim())
        .map_err(|e| format!("неожиданный ответ claude: {e}\n{}", stdout.trim()))?;
    let reply = value
        .get("result")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let number = |key: &str| {
        value
            .pointer(&format!("/usage/{key}"))
            .and_then(Value::as_i64)
            .unwrap_or(0)
    };
    Ok(RunResult {
        reply,
        usage: Some(Usage {
            input: number("input_tokens"),
            cache_write: number("cache_creation_input_tokens"),
            cache_read: number("cache_read_input_tokens"),
            output: number("output_tokens"),
            cost: value
                .get("total_cost_usd")
                .and_then(Value::as_f64)
                .unwrap_or(0.0),
        }),
    })
}

fn parse_opencode(stdout: &str) -> RunResult {
    let mut reply = String::new();
    let mut usage = None;
    for line in stdout.lines() {
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        match value.get("type").and_then(Value::as_str) {
            Some("text") => {
                if let Some(text) = value.pointer("/part/text").and_then(Value::as_str) {
                    reply.push_str(text);
                }
            }
            Some("step_finish") => {
                let tokens = value.pointer("/part/tokens");
                let number = |key: &str| {
                    tokens
                        .and_then(|t| t.get(key))
                        .and_then(Value::as_i64)
                        .unwrap_or(0)
                };
                usage = Some(Usage {
                    input: number("input"),
                    cache_write: tokens
                        .and_then(|t| t.pointer("/cache/write"))
                        .and_then(Value::as_i64)
                        .unwrap_or(0),
                    cache_read: tokens
                        .and_then(|t| t.pointer("/cache/read"))
                        .and_then(Value::as_i64)
                        .unwrap_or(0),
                    output: number("output"),
                    cost: value
                        .pointer("/part/cost")
                        .and_then(Value::as_f64)
                        .unwrap_or(0.0),
                });
            }
            _ => {}
        }
    }
    if reply.is_empty() {
        reply = stdout.trim().to_string();
    }
    RunResult { reply, usage }
}

pub fn pick_session(provider: Provider) -> Result<Session, String> {
    let mut sessions = provider.sessions()?;
    if sessions.is_empty() {
        return Err(match provider {
            Provider::Claude => format!(
                "сессий Claude Code не найдено в {}",
                paths::projects_dir().display()
            ),
            Provider::Opencode => "сессий OpenCode не найдено".into(),
        });
    }
    let display: Vec<String> = sessions
        .iter()
        .map(|s| {
            format!(
                "{:<8} │ {:<28} │ {}",
                ago(s.mtime),
                paths::tilde(&s.cwd),
                s.title
            )
        })
        .collect();

    let index = if cfg!(unix) && platform::has_command("fzf") {
        fzf_pick(provider, &sessions, &display)?
    } else {
        for (i, d) in display.iter().enumerate() {
            eprintln!("{:3}) {d}", i + 1);
        }
        let answer = platform::read_line("Номер сессии: ")?;
        match answer.trim().parse::<usize>() {
            Ok(n) if (1..=sessions.len()).contains(&n) => n - 1,
            _ => return Err("неверный номер".into()),
        }
    };
    Ok(sessions.swap_remove(index))
}

#[cfg(unix)]
fn fzf_pick(provider: Provider, sessions: &[Session], display: &[String]) -> Result<usize, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let input: String = sessions
        .iter()
        .zip(display)
        .enumerate()
        .map(|(i, (s, d))| {
            let preview = s
                .file
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_default();
            format!("{i}\t{preview}\t{d}\n")
        })
        .collect();
    let mut command = std::process::Command::new("fzf");
    command.args([
        "--delimiter=\t",
        "--with-nth=3",
        "--prompt=Сессия> ",
        "--header=Выбери сессию (Enter — выбрать, Esc — отмена)",
        "--height=80%",
        "--layout=reverse",
        "--preview-window=down:50%:wrap",
    ]);
    if provider == Provider::Claude {
        command.arg(format!(
            "--preview={} __preview {{2}}",
            platform::shell_quote(&exe.display().to_string())
        ));
    }
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|e| format!("fzf: {e}"))?;
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .map_err(|e| e.to_string())?;
    let output = child.wait_with_output().map_err(|e| e.to_string())?;
    if !output.status.success() {
        return Err("отменено".into());
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    stdout
        .split('\t')
        .next()
        .and_then(|i| i.trim().parse().ok())
        .ok_or_else(|| "отменено".into())
}

#[cfg(not(unix))]
fn fzf_pick(
    _provider: Provider,
    _sessions: &[Session],
    _display: &[String],
) -> Result<usize, String> {
    Err("fzf недоступен".into())
}

pub fn preview(file: &Path) {
    let Ok(f) = File::open(file) else { return };
    let mut lines = Vec::new();
    for line in BufReader::new(f).lines().map_while(|l| l.ok()) {
        let Ok(value) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let kind = value.get("type").and_then(Value::as_str).unwrap_or("");
        let flag = |k: &str| value.get(k).and_then(Value::as_bool).unwrap_or(false);
        if !(kind == "user" || kind == "assistant") || flag("isMeta") || flag("isSidechain") {
            continue;
        }
        let text = match value.pointer("/message/content") {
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
        lines.push(format!(
            "{mark}{}",
            text.chars().take(400).collect::<String>()
        ));
    }
    let start = lines.len().saturating_sub(30);
    for line in &lines[start..] {
        println!("{line}");
    }
}

fn claude_sessions() -> Vec<Session> {
    let mut out: Vec<Session> = fs::read_dir(paths::projects_dir())
        .into_iter()
        .flatten()
        .flatten()
        .flat_map(|d| fs::read_dir(d.path()).into_iter().flatten().flatten())
        .filter(|f| f.path().extension().is_some_and(|x| x == "jsonl"))
        .filter_map(|f| read_claude_session(&f.path()))
        .collect();
    out.sort_by_key(|s| std::cmp::Reverse(s.mtime));
    out
}

fn read_claude_session(file: &Path) -> Option<Session> {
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
    for line in BufReader::new(File::open(file).ok()?)
        .lines()
        .map_while(|l| l.ok())
    {
        let Ok(value) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let string = |key: &str| value.get(key).and_then(Value::as_str).map(String::from);
        if id.is_none() {
            id = string("sessionId");
        }
        if cwd.is_none() {
            cwd = string("cwd");
        }
        match value.get("type").and_then(Value::as_str) {
            Some("custom-title") => custom = string("customTitle").or_else(|| string("title")),
            Some("agent-name") => name = string("agentName"),
            Some("ai-title") => ai = string("aiTitle"),
            Some("user") => {
                let flag = |k: &str| value.get(k).and_then(Value::as_bool).unwrap_or(false);
                if flag("isMeta") || flag("isSidechain") {
                    continue;
                }
                if let Some(text) = value.pointer("/message/content").and_then(Value::as_str)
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
    let title = clean_title(&custom.or(name).or(ai).or(first)?);
    Some(Session {
        mtime,
        file: Some(file.to_path_buf()),
        id: id?,
        cwd: PathBuf::from(cwd?),
        title,
    })
}

fn opencode_sessions() -> Result<Vec<Session>, String> {
    match opencode_sessions_api() {
        Ok(sessions) => Ok(sessions),
        Err(api_error) => opencode_sessions_cli()
            .map_err(|cli_error| format!("OpenCode: {api_error}; резервный список: {cli_error}")),
    }
}

fn opencode_sessions_api() -> Result<Vec<Session>, String> {
    let mut command = platform::command("opencode")?;
    command
        .args([
            "api",
            "session.list",
            "--param",
            "limit=200",
            "--param",
            "order=desc",
            "--param",
            "archived=false",
            "--param",
            "parentID=null",
        ])
        .stdin(Stdio::null());
    let output = command.output().map_err(|e| format!("opencode api: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "opencode api завершился с ошибкой: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let value: Value = serde_json::from_slice(&output.stdout)
        .map_err(|e| format!("неожиданный ответ opencode api: {e}"))?;
    let data = value
        .get("data")
        .and_then(Value::as_array)
        .ok_or("в ответе opencode api нет списка сессий")?;
    let mut sessions: Vec<Session> = data
        .iter()
        .filter_map(|item| {
            let id = item.get("id").and_then(Value::as_str)?.to_string();
            let title = clean_title(
                item.get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("Без названия"),
            );
            let cwd = item
                .pointer("/location/directory")
                .and_then(Value::as_str)
                .map(PathBuf::from)
                .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
            let mtime = item
                .pointer("/time/updated")
                .and_then(Value::as_i64)
                .unwrap_or(0)
                / 1000;
            Some(Session {
                mtime,
                file: None,
                id,
                cwd,
                title,
            })
        })
        .collect();
    sessions.sort_by_key(|s| std::cmp::Reverse(s.mtime));
    Ok(sessions)
}

fn opencode_sessions_cli() -> Result<Vec<Session>, String> {
    let cwd = std::env::current_dir().or_else(|_| {
        let dir = paths::default_dir();
        fs::create_dir_all(&dir)?;
        Ok::<PathBuf, std::io::Error>(dir)
    });
    let cwd = cwd.map_err(|e| e.to_string())?;
    let mut command = platform::command("opencode")?;
    command
        .args(["session", "list", "--format", "json", "--max-count", "200"])
        .current_dir(&cwd)
        .env("PWD", &cwd)
        .stdin(Stdio::null());
    let output = command
        .output()
        .map_err(|e| format!("opencode session list: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "opencode session list завершился с ошибкой: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let data: Value = serde_json::from_slice(&output.stdout)
        .map_err(|e| format!("неожиданный ответ opencode session list: {e}"))?;
    let items = data.as_array().ok_or("ожидался JSON-массив сессий")?;
    let mut sessions: Vec<Session> = items
        .iter()
        .filter_map(|item| {
            let id = item.get("id").and_then(Value::as_str)?.to_string();
            let title = clean_title(
                item.get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("Без названия"),
            );
            let cwd = item
                .get("directory")
                .and_then(Value::as_str)
                .map(PathBuf::from)
                .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
            let mtime = item.get("updated").and_then(Value::as_i64).unwrap_or(0) / 1000;
            Some(Session {
                mtime,
                file: None,
                id,
                cwd,
                title,
            })
        })
        .collect();
    sessions.sort_by_key(|s| std::cmp::Reverse(s.mtime));
    Ok(sessions)
}

fn clean_title(title: &str) -> String {
    title
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(100)
        .collect()
}

fn ago(timestamp: i64) -> String {
    if timestamp <= 0 {
        return "?".into();
    }
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
        - timestamp;
    if seconds < 3600 {
        format!("{}m ago", seconds.max(0) / 60)
    } else if seconds < 86400 {
        format!("{}h ago", seconds / 3600)
    } else {
        format!("{}d ago", seconds / 86400)
    }
}

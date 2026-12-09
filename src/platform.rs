//! Платформенные операции: поиск программ, отсоединение демона, уведомления,
//! ввод текста в активное окно и чтение строки из терминала.

use std::env;
use std::ffi::OsStr;
use std::fs;
#[cfg(unix)]
use std::io::BufReader;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
#[cfg(windows)]
use std::time::{SystemTime, UNIX_EPOCH};

pub fn find_command(name: &str) -> Option<PathBuf> {
    find_command_in(name, env::var_os("PATH").as_deref())
}

/// Ищет программу в заданном PATH. У задач сохранён свой PATH, поэтому демон
/// службы не зависит от урезанного окружения systemd/launchd/планировщика.
pub fn find_command_in(name: &str, search_path: Option<&OsStr>) -> Option<PathBuf> {
    let path = Path::new(name);
    if path.components().count() > 1 || path.is_absolute() {
        return path.is_file().then(|| path.to_path_buf());
    }

    let dirs = search_path?;
    #[cfg(windows)]
    {
        let mut extensions = env::var("PATHEXT")
            .unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".into())
            .split(';')
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect::<Vec<_>>();
        extensions.insert(0, String::new());
        for dir in env::split_paths(dirs) {
            for ext in &extensions {
                let candidate = dir.join(format!("{name}{ext}"));
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }
    #[cfg(not(windows))]
    {
        for dir in env::split_paths(dirs) {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

pub fn has_command(name: &str) -> bool {
    find_command(name).is_some()
}

pub fn has_command_in(name: &str, search_path: Option<&OsStr>) -> bool {
    match search_path {
        Some(path) => find_command_in(name, Some(path)).is_some(),
        None => has_command(name),
    }
}

/// Готовит команду по имени программы. На Windows обёртывает .cmd/.bat,
/// потому что CreateProcess не умеет запускать их напрямую.
pub fn command(name: &str) -> Result<Command, String> {
    let path = find_command(name).ok_or_else(|| format!("команда {name} не найдена в PATH"))?;
    Ok(command_from_path(path))
}

pub fn command_in(name: &str, search_path: Option<&OsStr>) -> Result<Command, String> {
    let found = match search_path {
        Some(path) => find_command_in(name, Some(path)),
        None => find_command(name),
    };
    let path = found.ok_or_else(|| format!("команда {name} не найдена в PATH"))?;
    Ok(command_from_path(path))
}

fn command_from_path(path: PathBuf) -> Command {
    #[cfg(windows)]
    {
        let batch = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("cmd") || e.eq_ignore_ascii_case("bat"));
        if batch {
            let mut c = Command::new("cmd");
            c.arg("/C").arg(path);
            return c;
        }
    }
    Command::new(path)
}

pub fn detach(command: &mut Command) {
    #[cfg(unix)]
    unsafe {
        use std::os::unix::process::CommandExt;
        command.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        command.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    }
}

pub fn stop_pid(pid: u32) {
    #[cfg(unix)]
    unsafe {
        libc::kill(pid as libc::pid_t, libc::SIGTERM);
    }
    #[cfg(windows)]
    {
        let _ = Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/F"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

pub fn notify_with_path(title: &str, body: &str, search_path: Option<&OsStr>) {
    let title = one_line(title, 120);
    let body = one_line(body, 300);

    #[cfg(target_os = "macos")]
    {
        if let Ok(mut command) = command_in("osascript", search_path) {
            let script = format!(
                "display notification \"{}\" with title \"{}\"",
                applescript_string(&body),
                applescript_string(&title)
            );
            let _ = command
                .args(["-e", &script])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if let Ok(mut command) = command_in("notify-send", search_path) {
            let _ = command
                .args([title.as_str(), body.as_str()])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }

    #[cfg(windows)]
    {
        if has_command_in("powershell", search_path) {
            let xml = format!(
                "<toast><visual><binding template=\"ToastGeneric\"><text>{}</text><text>{}</text></binding></visual></toast>",
                xml_escape(&title),
                xml_escape(&body)
            );
            let script = format!(
                "[Windows.UI.Notifications.ToastNotificationManager, Windows.UI.Notifications, ContentType = WindowsRuntime] | Out-Null\n\
                 [Windows.Data.Xml.Dom.XmlDocument, Windows.Data.Xml.Dom.XmlDocument, ContentType = WindowsRuntime] | Out-Null\n\
                 $xml = New-Object Windows.Data.Xml.Dom.XmlDocument\n\
                 $xml.LoadXml('{}')\n\
                 $toast = New-Object Windows.UI.Notifications.ToastNotification $xml\n\
                 $app = '{{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}}\\WindowsPowerShell\\v1.0\\powershell.exe'\n\
                 [Windows.UI.Notifications.ToastNotificationManager]::CreateToastNotifier($app).Show($toast)\n",
                powershell_string(&xml)
            );
            run_powershell(&script, search_path);
        }
    }
}

pub fn check_send_keys() -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        if !has_command("osascript") {
            return Err("для -k нужен osascript (macOS)".into());
        }
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if !has_command("wtype") && !has_command("xdotool") {
            return Err("для -k нужен wtype (Wayland) или xdotool (X11)".into());
        }
    }
    #[cfg(windows)]
    {
        if !has_command("powershell") {
            return Err("для -k нужен PowerShell".into());
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        return Err("-k не поддерживается на этой платформе".into());
    }
    Ok(())
}

pub fn send_keys_with_path(text: &str, search_path: Option<&OsStr>) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        if !has_command_in("osascript", search_path) {
            return Err("для -k нужен osascript (macOS)".into());
        }
        let mut command = command_in("osascript", search_path)?;
        let text = one_line(text, 2000);
        let script = format!(
            "tell application \"System Events\" to keystroke \"{}\"\n\
             tell application \"System Events\" to key code 36",
            applescript_string(&text)
        );
        let status = command
            .args(["-e", &script])
            .status()
            .map_err(|e| format!("osascript: {e}"))?;
        return status
            .success()
            .then_some(())
            .ok_or_else(|| "osascript завершился с ошибкой".into());
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if has_command_in("wtype", search_path) {
            run_key_tool("wtype", &["--", text], search_path)?;
            run_key_tool("wtype", &["-k", "Return"], search_path)?;
            return Ok(());
        }
        if has_command_in("xdotool", search_path) {
            run_key_tool(
                "xdotool",
                &["type", "--clearmodifiers", "--", text],
                search_path,
            )?;
            run_key_tool("xdotool", &["key", "Return"], search_path)?;
            return Ok(());
        }
        Err("для -k нужен wtype (Wayland) или xdotool (X11)".into())
    }

    #[cfg(windows)]
    {
        if !has_command_in("powershell", search_path) {
            return Err("для -k нужен PowerShell".into());
        }
        let text = powershell_string(&escape_send_keys(&one_line(text, 2000)));
        let script = format!(
            "Add-Type -AssemblyName System.Windows.Forms\n\
             [System.Windows.Forms.SendKeys]::SendWait('{}')\n\
             Start-Sleep -Milliseconds 100\n\
             [System.Windows.Forms.SendKeys]::SendWait('{{ENTER}}')\n",
            text
        );
        run_powershell(&script, search_path);
        return Ok(());
    }

    #[cfg(not(any(unix, windows)))]
    {
        let _ = text;
        Err("-k не поддерживается на этой платформе".into())
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
fn run_key_tool(program: &str, args: &[&str], search_path: Option<&OsStr>) -> Result<(), String> {
    let mut command = command_in(program, search_path)?;
    let status = command
        .args(args)
        .stdin(Stdio::null())
        .status()
        .map_err(|e| format!("{program}: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("{program} завершился с ошибкой"))
    }
}

pub fn read_line(prompt: &str) -> Result<String, String> {
    eprint!("{prompt}");
    let _ = std::io::stderr().flush();
    let mut answer = String::new();

    #[cfg(unix)]
    {
        if let Ok(file) = fs::File::open("/dev/tty") {
            BufReader::new(file)
                .read_line(&mut answer)
                .map_err(|e| e.to_string())?;
            return Ok(answer);
        }
    }

    std::io::stdin()
        .lock()
        .read_line(&mut answer)
        .map_err(|e| e.to_string())?;
    Ok(answer)
}

#[cfg(unix)]
pub fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

fn one_line(text: &str, limit: usize) -> String {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    text.chars().take(limit).collect()
}

#[cfg(target_os = "macos")]
fn applescript_string(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

#[cfg(windows)]
fn powershell_string(s: &str) -> String {
    s.replace('\'', "''")
}

#[cfg(windows)]
fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

#[cfg(windows)]
fn escape_send_keys(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        match c {
            '+' | '^' | '%' | '~' | '(' | ')' | '{' | '}' | '[' | ']' => {
                out.push('{');
                out.push(c);
                out.push('}');
            }
            '\n' => out.push_str("{ENTER}"),
            '\r' => {}
            _ => out.push(c),
        }
    }
    out
}

#[cfg(windows)]
fn run_powershell(script: &str, search_path: Option<&OsStr>) {
    let script_path = env::temp_dir().join(format!(
        "nemote-{}-{}.ps1",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    if fs::write(&script_path, script).is_err() {
        return;
    }
    let Ok(mut command) = command_in("powershell", search_path) else {
        return;
    };
    let _ = command
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-WindowStyle",
            "Hidden",
            "-File",
        ])
        .arg(&script_path)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    let _ = fs::remove_file(script_path);
}

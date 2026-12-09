//! Системный автозапуск: systemd --user в Linux, launchd в macOS,
//! планировщик заданий в Windows.

#[cfg(target_os = "linux")]
mod imp {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process::Command;

    use crate::{paths, platform};

    const UNIT_NAME: &str = "claude-at.service";

    fn unit_path() -> PathBuf {
        paths::config_dir().join("systemd/user").join(UNIT_NAME)
    }

    fn systemctl(args: &[&str]) -> Result<String, String> {
        let mut command = platform::command("systemctl")?;
        let output = command
            .arg("--user")
            .args(args)
            .output()
            .map_err(|e| format!("systemctl: {e}"))?;
        let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if output.status.success() {
            Ok(text)
        } else {
            Err(format!(
                "systemctl --user {}: {}",
                args.join(" "),
                String::from_utf8_lossy(&output.stderr).trim()
            ))
        }
    }

    fn enabled() -> bool {
        systemctl(&["is-enabled", UNIT_NAME]).is_ok_and(|s| s == "enabled")
    }

    fn active() -> bool {
        systemctl(&["is-active", UNIT_NAME]).is_ok_and(|s| s == "active")
    }

    fn linger_enabled() -> bool {
        let user = std::env::var("USER").unwrap_or_default();
        Command::new("loginctl")
            .args(["show-user", &user, "-p", "Linger", "--value"])
            .output()
            .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).trim() == "yes")
    }

    fn loginctl_linger(enable: bool) -> Result<(), String> {
        let user = std::env::var("USER").unwrap_or_default();
        let verb = if enable {
            "enable-linger"
        } else {
            "disable-linger"
        };
        let status = Command::new("loginctl")
            .args([verb, &user])
            .status()
            .map_err(|e| e.to_string())?;
        if status.success() {
            Ok(())
        } else {
            Err(format!("loginctl {verb} завершился с ошибкой"))
        }
    }

    fn linger_marker() -> PathBuf {
        paths::state_dir().join("linger-by-claude-at")
    }

    fn systemd_path(path: &Path) -> String {
        let text = path.display().to_string();
        if text.contains(char::is_whitespace) {
            format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))
        } else {
            text
        }
    }

    pub fn enable(exe: &Path) -> Result<(), String> {
        let state_env = std::env::var_os("XDG_STATE_HOME")
            .map(|value| {
                format!(
                    "Environment=XDG_STATE_HOME={}\n",
                    systemd_path(Path::new(&value))
                )
            })
            .unwrap_or_default();
        let unit = format!(
            "[Unit]\n\
             Description=claude-at: отложенные сообщения Claude Code и OpenCode\n\
             \n\
             [Service]\n\
             Type=simple\n\
             ExecStart={} daemon --service\n\
             {}Restart=on-failure\n\
             RestartSec=5\n\
             \n\
             [Install]\n\
             WantedBy=default.target\n",
            systemd_path(exe),
            state_env
        );
        let path = unit_path();
        fs::create_dir_all(path.parent().unwrap()).map_err(|e| e.to_string())?;
        fs::write(&path, unit).map_err(|e| format!("{}: {e}", path.display()))?;
        systemctl(&["daemon-reload"])?;
        systemctl(&["enable", "--now", UNIT_NAME])?;

        if !linger_enabled() {
            loginctl_linger(true)?;
            let _ = fs::write(linger_marker(), "");
        }
        println!("служба включена: задачи выполняются в фоне и переживают перезагрузку");
        println!("(работает и без входа в систему; уведомления и -k — только когда ты залогинен)");
        Ok(())
    }

    pub fn disable() -> Result<(), String> {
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
        Ok(())
    }

    pub fn status() -> Result<(), String> {
        let state = if enabled() {
            if active() {
                "включена, работает"
            } else {
                "включена, но не работает"
            }
        } else {
            "выключена"
        };
        println!("служба:  {state}");
        println!(
            "linger:  {}",
            if linger_enabled() {
                "да (стартует при загрузке)"
            } else {
                "нет"
            }
        );
        Ok(())
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use std::fs;
    use std::path::{Path, PathBuf};

    use crate::{paths, platform};

    const LABEL: &str = "com.nemote.claude-at";
    const PLIST_NAME: &str = "com.nemote.claude-at.plist";

    fn plist_path() -> PathBuf {
        paths::home().join("Library/LaunchAgents").join(PLIST_NAME)
    }

    fn launchctl(args: &[&str]) -> Result<std::process::Output, String> {
        let mut command = platform::command("launchctl")?;
        command
            .args(args)
            .output()
            .map_err(|e| format!("launchctl: {e}"))
    }

    fn loaded() -> bool {
        launchctl(&["list", LABEL]).is_ok_and(|o| o.status.success())
    }

    fn xml_escape(value: &str) -> String {
        value
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;")
    }

    pub fn enable(exe: &Path) -> Result<(), String> {
        let path = plist_path();
        fs::create_dir_all(path.parent().unwrap()).map_err(|e| e.to_string())?;
        let log_dir = paths::state_dir();
        fs::create_dir_all(&log_dir).map_err(|e| e.to_string())?;
        let stdout = xml_escape(&log_dir.join("service.log").display().to_string());
        let stderr = xml_escape(&log_dir.join("service.err").display().to_string());
        let environment = std::env::var_os("XDG_STATE_HOME")
            .map(|value| {
                format!(
                    "  <key>EnvironmentVariables</key>\n\
                     <dict>\n\
                       <key>XDG_STATE_HOME</key><string>{}</string>\n\
                     </dict>\n",
                    xml_escape(&value.to_string_lossy())
                )
            })
            .unwrap_or_default();
        let plist = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
             <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
             <plist version=\"1.0\">\n\
             <dict>\n\
               <key>Label</key><string>{LABEL}</string>\n\
               <key>ProgramArguments</key>\n\
               <array>\n\
                 <string>{}</string>\n\
                 <string>daemon</string>\n\
                 <string>--service</string>\n\
               </array>\n\
               <key>RunAtLoad</key><true/>\n\
               <key>KeepAlive</key><true/>\n\
               <key>StandardOutPath</key><string>{stdout}</string>\n\
               <key>StandardErrorPath</key><string>{stderr}</string>\n\
             {environment}</dict>\n\
             </plist>\n",
            xml_escape(&exe.display().to_string()),
            environment = environment
        );
        fs::write(&path, plist).map_err(|e| format!("{}: {e}", path.display()))?;

        let _ = launchctl(&["unload", "-w", &path.display().to_string()]);
        let output = launchctl(&["load", "-w", &path.display().to_string()])?;
        if !output.status.success() {
            return Err(format!(
                "launchctl load: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
        println!("служба включена: launchd запускает задачи при входе в систему");
        Ok(())
    }

    pub fn disable() -> Result<(), String> {
        let path = plist_path();
        if path.exists() {
            let path_text = path.display().to_string();
            let _ = launchctl(&["unload", "-w", &path_text]);
            fs::remove_file(&path).map_err(|e| e.to_string())?;
        }
        println!("служба выключена");
        Ok(())
    }

    pub fn status() -> Result<(), String> {
        let installed = plist_path().exists();
        let running = loaded();
        let state = if installed && running {
            "включена, работает"
        } else if installed {
            "включена, но не работает"
        } else {
            "выключена"
        };
        println!("служба:  {state}");
        println!("автозапуск: при входе в систему (launchd)");
        Ok(())
    }
}

#[cfg(windows)]
mod imp {
    use std::path::Path;

    use crate::platform;

    const TASK_NAME: &str = "claude-at";

    fn schtasks(args: &[&str]) -> Result<std::process::Output, String> {
        let mut command = platform::command("schtasks")?;
        command
            .args(args)
            .output()
            .map_err(|e| format!("schtasks: {e}"))
    }

    fn registered() -> bool {
        schtasks(&["/Query", "/TN", TASK_NAME]).is_ok_and(|o| o.status.success())
    }

    pub fn enable(exe: &Path) -> Result<(), String> {
        let task = format!("\"{}\" daemon --service", exe.display());
        let output = schtasks(&[
            "/Create", "/TN", TASK_NAME, "/SC", "ONLOGON", "/RL", "LIMITED", "/TR", &task, "/F",
        ])?;
        if !output.status.success() {
            return Err(format!(
                "schtasks /Create: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
        let _ = schtasks(&["/Run", "/TN", TASK_NAME]);
        println!("служба включена: планировщик запускает задачи при входе в систему");
        Ok(())
    }

    pub fn disable() -> Result<(), String> {
        let _ = schtasks(&["/End", "/TN", TASK_NAME]);
        if registered() {
            let output = schtasks(&["/Delete", "/TN", TASK_NAME, "/F"])?;
            if !output.status.success() {
                return Err(format!(
                    "schtasks /Delete: {}",
                    String::from_utf8_lossy(&output.stderr).trim()
                ));
            }
        }
        println!("служба выключена");
        Ok(())
    }

    pub fn status() -> Result<(), String> {
        println!(
            "служба:  {}",
            if registered() {
                "включена (запуск при входе)"
            } else {
                "выключена"
            }
        );
        println!("автозапуск: при входе в систему (планировщик заданий Windows)");
        Ok(())
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
mod imp {
    use std::path::Path;

    pub fn enable(_exe: &Path) -> Result<(), String> {
        Err("сервисный режим не поддерживается на этой платформе".into())
    }

    pub fn disable() -> Result<(), String> {
        Err("сервисный режим не поддерживается на этой платформе".into())
    }

    pub fn status() -> Result<(), String> {
        println!("служба:  не поддерживается на этой платформе");
        Ok(())
    }
}

pub use imp::{disable, enable, status};

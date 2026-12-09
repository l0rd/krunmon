//! The command line of the monitor, a subset of that of conmon.

use std::path::PathBuf;
use std::time::Duration;

#[derive(Debug, Default, PartialEq)]
pub struct Config {
    /// The container ID.
    pub id: String,
    /// Directory for the sockets, also the working directory.
    pub run_dir: PathBuf,
    pub vm_config: PathBuf,
    pub pidfile: Option<PathBuf>,
    pub exit_dir: PathBuf,
    pub persist_dir: PathBuf,
    pub log: LogDriver,
    pub log_size_max: Option<u64>,
    pub log_tag: Option<String>,
    pub log_max_files: u32,
    /// Keep standard input of the container open, and send it what attached
    /// clients send.
    pub stdin: bool,
    /// The container has a terminal.
    pub terminal: bool,
    /// The bundle directory of Podman, where the control FIFO goes.
    pub bundle: Option<PathBuf>,
    pub timeout: Option<Duration>,
    pub exit_command: Vec<String>,
}

#[derive(Debug, Default, PartialEq)]
pub enum LogDriver {
    #[default]
    None,
    K8sFile(PathBuf),
    Passthrough,
}

pub fn parse(args: Vec<String>) -> Result<Config, String> {
    let mut cfg = Config::default();
    let mut exit_args = Vec::new();
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        let (name, inline) = match arg.split_once('=') {
            Some((name, value)) if name.starts_with("--") => {
                (name.to_string(), Some(value.to_string()))
            }
            _ => (arg, None),
        };
        match name.as_str() {
            "-i" => cfg.stdin = true,
            "-t" => cfg.terminal = true,
            _ => {}
        }
        if matches!(name.as_str(), "-i" | "-t") {
            continue;
        }
        let value = inline
            .or_else(|| args.next())
            .ok_or_else(|| format!("{name} needs a value"))?;
        match name.as_str() {
            "-c" | "--cid" => cfg.id = value,
            "--run-dir" => cfg.run_dir = value.into(),
            "-b" | "--bundle" => cfg.bundle = Some(value.into()),
            "--vm-config" => cfg.vm_config = value.into(),
            "-p" | "--container-pidfile" => cfg.pidfile = Some(value.into()),
            "--exit-dir" => cfg.exit_dir = value.into(),
            "--persist-dir" => cfg.persist_dir = value.into(),
            "-l" | "--log-path" => cfg.log = parse_log(&value)?,
            "--log-size-max" => cfg.log_size_max = Some(number(&name, &value)?),
            "--log-max-files" => cfg.log_max_files = number(&name, &value)?,
            "--log-tag" => cfg.log_tag = Some(value),
            "--timeout" => cfg.timeout = Some(Duration::from_secs(number(&name, &value)?)),
            "--exit-command" => cfg.exit_command = vec![value],
            "--exit-command-arg" => exit_args.push(value),
            _ => return Err(format!("unknown option {name}")),
        }
    }
    if !cfg.exit_command.is_empty() {
        cfg.exit_command.extend(exit_args);
    }
    check_id("container ID", &cfg.id)?;
    check_absolute(&[
        ("--run-dir", &cfg.run_dir),
        ("--vm-config", &cfg.vm_config),
        ("--exit-dir", &cfg.exit_dir),
        ("--persist-dir", &cfg.persist_dir),
    ])?;
    if let Some(bundle) = &cfg.bundle {
        check_absolute(&[("--bundle", bundle)])?;
    }
    Ok(cfg)
}

/// The command line of `krunmon exec`, which runs a command for an exec
/// session.
#[derive(Debug, Default, PartialEq)]
pub struct ExecConfig {
    /// The container ID.
    pub id: String,
    /// The exec session ID.
    pub session: String,
    /// The run directory of the container, with the control socket of its
    /// monitor.
    pub run_dir: PathBuf,
    /// The bundle directory of the session, for its attach socket and
    /// control FIFO; also the working directory.
    pub bundle: PathBuf,
    /// Where the exit file goes, named after the container.
    pub exit_dir: PathBuf,
    /// The command, for the guest.
    pub config: PathBuf,
    pub terminal: bool,
    pub stdin: bool,
    pub exit_command: Vec<String>,
    pub exit_delay: Option<Duration>,
}

pub fn parse_exec(args: Vec<String>) -> Result<ExecConfig, String> {
    let mut cfg = ExecConfig::default();
    let mut exit_args = Vec::new();
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        let (name, inline) = match arg.split_once('=') {
            Some((name, value)) if name.starts_with("--") => {
                (name.to_string(), Some(value.to_string()))
            }
            _ => (arg, None),
        };
        match name.as_str() {
            "-i" => cfg.stdin = true,
            "-t" => cfg.terminal = true,
            _ => {}
        }
        if matches!(name.as_str(), "-i" | "-t") {
            continue;
        }
        let value = inline
            .or_else(|| args.next())
            .ok_or_else(|| format!("{name} needs a value"))?;
        match name.as_str() {
            "-c" | "--cid" => cfg.id = value,
            "-u" | "--session" => cfg.session = value,
            "--run-dir" => cfg.run_dir = value.into(),
            "-b" | "--bundle" => cfg.bundle = value.into(),
            "--exit-dir" => cfg.exit_dir = value.into(),
            "--exec-config" => cfg.config = value.into(),
            "--exit-command" => cfg.exit_command = vec![value],
            "--exit-command-arg" => exit_args.push(value),
            "--exit-delay" => cfg.exit_delay = Some(Duration::from_secs(number(&name, &value)?)),
            _ => return Err(format!("unknown option {name}")),
        }
    }
    if !cfg.exit_command.is_empty() {
        cfg.exit_command.extend(exit_args);
    }
    check_id("container ID", &cfg.id)?;
    check_id("session ID", &cfg.session)?;
    check_absolute(&[
        ("--run-dir", &cfg.run_dir),
        ("--bundle", &cfg.bundle),
        ("--exit-dir", &cfg.exit_dir),
        ("--exec-config", &cfg.config),
    ])?;
    Ok(cfg)
}

/// IDs become file names.
fn check_id(what: &str, id: &str) -> Result<(), String> {
    if id.is_empty() || !id.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return Err(format!("invalid {what} {id:?}"));
    }
    Ok(())
}

fn check_absolute(paths: &[(&str, &PathBuf)]) -> Result<(), String> {
    for (name, path) in paths {
        if !path.is_absolute() {
            return Err(format!("{name} must be an absolute path"));
        }
    }
    Ok(())
}

fn number<T: std::str::FromStr>(name: &str, value: &str) -> Result<T, String> {
    value
        .parse()
        .map_err(|_| format!("invalid value {value:?} for {name}"))
}

fn parse_log(value: &str) -> Result<LogDriver, String> {
    match value.split_once(':') {
        Some(("k8s-file", path)) if path.starts_with('/') => Ok(LogDriver::K8sFile(path.into())),
        None if value == "none" => Ok(LogDriver::None),
        None if value == "passthrough" => Ok(LogDriver::Passthrough),
        _ => Err(format!("unsupported log driver {value:?}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_str(s: &str) -> Result<Config, String> {
        parse(s.split(' ').map(String::from).collect())
    }

    const REQUIRED: &str = "-c abc --run-dir /r --vm-config /v --exit-dir /e --persist-dir /p";

    #[test]
    fn all_options() {
        let cfg = parse_str(&format!(
            "{REQUIRED} -i -t -b /b -p /pid -l k8s-file:/log:1 --log-size-max 5 --log-max-files=2 --timeout=3 --exit-command /podman --exit-command-arg --root --exit-command-arg=x"
        ))
        .unwrap();
        assert!(cfg.stdin);
        assert!(cfg.terminal);
        assert_eq!(cfg.bundle, Some("/b".into()));
        assert_eq!(cfg.log, LogDriver::K8sFile("/log:1".into()));
        assert_eq!(cfg.log_size_max, Some(5));
        assert_eq!(cfg.log_max_files, 2);
        assert_eq!(cfg.timeout, Some(Duration::from_secs(3)));
        assert_eq!(cfg.exit_command, ["/podman", "--root", "x"]);
    }

    #[test]
    fn errors() {
        assert!(parse_str(REQUIRED).is_ok());
        for bad in [
            "-c ../x --run-dir /r --vm-config /v --exit-dir /e --persist-dir /p".to_string(),
            "-c abc --run-dir r --vm-config /v --exit-dir /e --persist-dir /p".to_string(),
            format!("{REQUIRED} --unknown x"),
            format!("{REQUIRED} --timeout"),
            format!("{REQUIRED} --timeout x"),
            format!("{REQUIRED} -l journald"),
            format!("{REQUIRED} -l k8s-file:relative"),
            format!("{REQUIRED} --bundle relative"),
        ] {
            assert!(parse_str(&bad).is_err(), "{bad}");
        }
    }

    fn parse_exec_str(s: &str) -> Result<ExecConfig, String> {
        parse_exec(s.split(' ').map(String::from).collect())
    }

    const EXEC_REQUIRED: &str =
        "-c abc -u def --run-dir /r --bundle /b --exit-dir /e --exec-config /c";

    #[test]
    fn exec_options() {
        let cfg = parse_exec_str(&format!(
            "{EXEC_REQUIRED} -t -i --exit-command /podman --exit-command-arg x --exit-delay 3"
        ))
        .unwrap();
        assert_eq!(cfg.session, "def");
        assert!(cfg.terminal && cfg.stdin);
        assert_eq!(cfg.exit_command, ["/podman", "x"]);
        assert_eq!(cfg.exit_delay, Some(Duration::from_secs(3)));
        for bad in [
            "-c abc -u ../d --run-dir /r --bundle /b --exit-dir /e --exec-config /c".to_string(),
            "-c abc --run-dir /r --bundle /b --exit-dir /e --exec-config /c".to_string(),
            "-c abc -u def --run-dir /r --bundle b --exit-dir /e --exec-config /c".to_string(),
            format!("{EXEC_REQUIRED} --exit-delay x"),
        ] {
            assert!(parse_exec_str(&bad).is_err(), "{bad}");
        }
    }
}

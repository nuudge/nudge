use anyhow::{Context, Result, bail};
use std::ffi::{CStr, OsString};
use std::io::{Read, Seek};
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

pub const TIMEOUT: Duration = Duration::from_secs(10);
const BEGIN: &str = "NUDGE-ENV-BEGIN";
const END: &str = "NUDGE-ENV-END";
const STDERR_TAIL_LINES: usize = 10;

pub type Env = Vec<(OsString, OsString)>;

// The user's login shell, from the passwd entry: the spawner has no SHELL or PATH.
#[derive(Debug, Clone)]
pub struct LoginShell {
    pub shell: PathBuf,
    pub user: OsString,
    pub home: OsString,
}

impl LoginShell {
    pub fn current() -> Result<Self> {
        let uid = unsafe { libc::getuid() };
        let mut pwd: libc::passwd = unsafe { std::mem::zeroed() };
        let mut found = std::ptr::null_mut();
        let mut buf = vec![0 as libc::c_char; 16384];
        let rc =
            unsafe { libc::getpwuid_r(uid, &mut pwd, buf.as_mut_ptr(), buf.len(), &mut found) };
        if rc != 0 || found.is_null() {
            bail!("no passwd entry for uid {uid}");
        }
        let field = |p: *const libc::c_char| unsafe { CStr::from_ptr(p) }.to_bytes().to_vec();
        let shell = field(pwd.pw_shell);
        anyhow::ensure!(
            !shell.is_empty(),
            "the passwd entry for uid {uid} names no shell"
        );
        Ok(Self {
            shell: PathBuf::from(OsString::from_vec(shell)),
            user: OsString::from_vec(field(pwd.pw_name)),
            home: std::env::var_os("HOME").context("HOME env var not set")?,
        })
    }

    // What a new terminal in `cwd` would have: the shell runs login and interactive so its
    // rc files load, then direnv and mise are applied by hand, since their prompt hooks
    // never fire under `-c`. `nudge_home` overrides the rc files so the session stays in
    // this instance.
    pub async fn env(&self, cwd: &Path, nudge_home: &Path, timeout: Duration) -> Result<Env> {
        let started = Instant::now();
        let mut env = self.capture(cwd, timeout).await.with_context(|| {
            format!(
                "capturing the environment of your login shell {} in {}",
                self.shell.display(),
                cwd.display()
            )
        })?;
        tracing::info!(
            shell = %self.shell.display(),
            ms = started.elapsed().as_millis() as u64,
            "captured the login environment"
        );
        env.retain(|(k, _)| k != "NUDGE_HOME");
        env.push(("NUDGE_HOME".into(), nudge_home.into()));
        Ok(env)
    }

    async fn capture(&self, cwd: &Path, timeout: Duration) -> Result<Env> {
        let script = script(&self.shell)?;
        anyhow::ensure!(cwd.is_dir(), "{} is not a directory", cwd.display());
        // Files, not pipes: a job the rc files leave running in the background would hold
        // a pipe open past the shell's exit.
        let (mut stdout, mut stderr) = (scratch_file()?, scratch_file()?);
        let mut command = tokio::process::Command::new(&self.shell);
        command
            .args(["-l", "-i", "-c", &script])
            .env_clear()
            .env("HOME", &self.home)
            .env("USER", &self.user)
            .env("LOGNAME", &self.user)
            .env("SHELL", &self.shell)
            .env("TERM", "dumb")
            .current_dir(cwd)
            .stdin(Stdio::null())
            .stdout(stdout.try_clone()?)
            .stderr(stderr.try_clone()?)
            .kill_on_drop(true);
        unsafe {
            // A new session, so an interactive shell has no controlling terminal to take
            // over, and the whole group can be killed on timeout.
            command.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = command.spawn().context("starting it")?;
        let pid = child
            .id()
            .context("it exited before it could be waited on")? as libc::pid_t;
        let status = match tokio::time::timeout(timeout, child.wait()).await {
            Ok(status) => status?,
            Err(_) => {
                unsafe { libc::kill(-pid, libc::SIGKILL) };
                let _ = child.wait().await;
                bail!(
                    "it didn't finish within {}s and was killed{}",
                    timeout.as_secs_f32(),
                    tail(&mut stderr)
                );
            }
        };
        if !status.success() {
            bail!("it exited ({status}){}", tail(&mut stderr));
        }
        let mut out = Vec::new();
        stdout.rewind()?;
        stdout.read_to_end(&mut out)?;
        match parse(&out) {
            Some(env) => Ok(env),
            None => bail!("it printed no environment{}", tail(&mut stderr)),
        }
    }
}

// The markers are NUL-delimited, so whatever the rc files print first can't fake them.
fn script(shell: &Path) -> Result<String> {
    let name = shell.file_name().unwrap_or_default().to_string_lossy();
    let print = format!(
        "/usr/bin/printf '\\000{BEGIN}\\000'; /usr/bin/env -0; /usr/bin/printf '{END}\\000'"
    );
    Ok(match name.as_ref() {
        "bash" | "zsh" => format!(
            "command -v direnv >/dev/null && eval \"$(direnv export {name})\"; \
             command -v mise >/dev/null && eval \"$(mise env -s {name})\"; {print}"
        ),
        "fish" => format!(
            "command -q direnv; and direnv export fish | source; \
             command -q mise; and mise env -s fish | source; {print}"
        ),
        _ => bail!(
            "unsupported login shell {}: nudge reads the environment from bash, zsh or fish",
            shell.display()
        ),
    })
}

// None unless the output holds both markers with only `K=V` entries between them.
fn parse(out: &[u8]) -> Option<Env> {
    let begin = format!("\0{BEGIN}\0");
    let start = out
        .windows(begin.len())
        .position(|w| w == begin.as_bytes())?
        + begin.len();
    let mut env = Vec::new();
    for entry in out[start..].split(|&b| b == 0) {
        if entry == END.as_bytes() {
            return Some(env);
        }
        let eq = entry.iter().position(|&b| b == b'=')?;
        env.push((
            OsString::from_vec(entry[..eq].to_vec()),
            OsString::from_vec(entry[eq + 1..].to_vec()),
        ));
    }
    None
}

// Unlinked at once: what it receives includes the user's secrets.
fn scratch_file() -> Result<std::fs::File> {
    let path = std::env::temp_dir().join(format!("nudge-env-{}", uuid::Uuid::new_v4().simple()));
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .with_context(|| format!("creating {}", path.display()))?;
    std::fs::remove_file(&path)?;
    Ok(file)
}

fn tail(stderr: &mut std::fs::File) -> String {
    let mut bytes = Vec::new();
    if stderr.rewind().is_err() || stderr.read_to_end(&mut bytes).is_err() {
        return String::new();
    }
    let text = String::from_utf8_lossy(&bytes);
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    if lines.is_empty() {
        return "; its stderr was empty".into();
    }
    let start = lines.len().saturating_sub(STDERR_TAIL_LINES);
    format!("; its stderr ends:\n{}", lines[start..].join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    struct Scratch(PathBuf);

    impl Drop for Scratch {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).ok();
        }
    }

    fn scratch() -> Scratch {
        let dir = std::env::temp_dir().join(format!("le-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        Scratch(dir.canonicalize().unwrap())
    }

    fn executable(path: &Path, body: &str) {
        std::fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    // A stand-in for the user's shell: `rc` plays the rc files, then the real script runs
    // under /bin/sh, as `-l -i -c <script>` puts it in $4.
    fn fake_shell(dir: &Path, name: &str, rc: &str) -> LoginShell {
        let bin = dir.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let shell = bin.join(name);
        executable(&shell, &format!("{rc}\nexec /bin/sh -c \"$4\""));
        LoginShell {
            shell,
            user: "tester".into(),
            home: dir.as_os_str().into(),
        }
    }

    fn get<'a>(env: &'a Env, key: &str) -> Option<&'a str> {
        env.iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.to_str().unwrap())
    }

    #[tokio::test]
    async fn rc_noise_is_skipped_and_the_shell_starts_clean_in_the_directory() {
        let dir = scratch();
        let login = fake_shell(
            &dir.0,
            "zsh",
            "printf 'motd\\000NUDGE-ENV junk\\n'; echo warn >&2; export FROM_RC='a=b c'",
        );
        let env = login.env(&dir.0, Path::new("/nh"), TIMEOUT).await.unwrap();
        assert_eq!(get(&env, "FROM_RC"), Some("a=b c"));
        assert_eq!(get(&env, "PWD"), Some(dir.0.to_str().unwrap()));
        assert_eq!(get(&env, "USER"), Some("tester"));
        assert_eq!(get(&env, "LOGNAME"), Some("tester"));
        assert_eq!(get(&env, "TERM"), Some("dumb"));
        assert_eq!(get(&env, "SHELL"), login.shell.to_str());
        assert_eq!(get(&env, "HOME"), dir.0.to_str());
        for leaked in ["NUDGE_LOG", "CARGO_PKG_NAME", "ANTHROPIC_API_KEY"] {
            assert_eq!(get(&env, leaked), None, "{leaked} leaked from the caller");
        }
    }

    #[tokio::test]
    async fn nudge_home_is_forced_over_the_rc_files() {
        let dir = scratch();
        let login = fake_shell(&dir.0, "bash", "export NUDGE_HOME=/elsewhere");
        let env = login
            .env(&dir.0, Path::new("/mine"), TIMEOUT)
            .await
            .unwrap();
        let homes: Vec<_> = env.iter().filter(|(k, _)| k == "NUDGE_HOME").collect();
        assert_eq!(homes.len(), 1, "{homes:?}");
        assert_eq!(get(&env, "NUDGE_HOME"), Some("/mine"));
    }

    #[tokio::test]
    async fn direnv_and_mise_exports_are_applied_in_order() {
        let dir = scratch();
        let tools = dir.0.join("tools");
        std::fs::create_dir_all(&tools).unwrap();
        executable(
            &tools.join("direnv"),
            "[ \"$1 $2\" = 'export zsh' ] && echo 'export FROM_DIRENV=\"$PWD\"; export SEEN=direnv'",
        );
        executable(
            &tools.join("mise"),
            "[ \"$1 $2 $3\" = 'env -s zsh' ] && echo \"export FROM_MISE=1; export SEEN=$SEEN+mise\"",
        );
        let login = fake_shell(
            &dir.0,
            "zsh",
            &format!("export PATH={}:/usr/bin:/bin", tools.display()),
        );
        let env = login.env(&dir.0, Path::new("/nh"), TIMEOUT).await.unwrap();
        assert_eq!(get(&env, "FROM_DIRENV"), dir.0.to_str());
        assert_eq!(get(&env, "FROM_MISE"), Some("1"));
        assert_eq!(get(&env, "SEEN"), Some("direnv+mise"));
    }

    #[tokio::test]
    async fn a_hung_shell_is_killed_with_its_whole_group() {
        let dir = scratch();
        let pid_file = dir.0.join("bg.pid");
        let login = fake_shell(
            &dir.0,
            "bash",
            &format!(
                "echo stuck-in-rc >&2; sleep 30 & echo $! > {}; sleep 30",
                pid_file.display()
            ),
        );
        let started = Instant::now();
        let err = login
            .env(&dir.0, Path::new("/nh"), Duration::from_secs(2))
            .await
            .unwrap_err();
        let err = format!("{err:#}");
        assert!(started.elapsed() < Duration::from_secs(8));
        assert!(
            err.contains("didn't finish within 2s") && err.contains("stuck-in-rc"),
            "{err}"
        );
        let bg: libc::pid_t = std::fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while unsafe { libc::kill(bg, 0) } == 0 {
            assert!(
                Instant::now() < deadline,
                "the rc file's background job survived"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    #[tokio::test]
    async fn a_failing_shell_reports_its_stderr_tail() {
        let dir = scratch();
        let login = fake_shell(
            &dir.0,
            "zsh",
            "echo early >&2; i=0; while [ $i -lt 15 ]; do echo line$i >&2; i=$((i+1)); done; exit 4",
        );
        let err = format!(
            "{:#}",
            login
                .env(&dir.0, Path::new("/nh"), TIMEOUT)
                .await
                .unwrap_err()
        );
        assert!(err.contains("exited") && err.contains('4'), "{err}");
        assert!(err.contains("line14") && err.contains("line5"), "{err}");
        assert!(!err.contains("early"), "only the tail: {err}");
    }

    #[tokio::test]
    async fn a_shell_that_prints_no_environment_fails() {
        let dir = scratch();
        let bin = dir.0.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let shell = bin.join("fish");
        executable(&shell, "echo 'fish: Unknown command' >&2; echo hello");
        let login = LoginShell {
            shell,
            user: "tester".into(),
            home: dir.0.as_os_str().into(),
        };
        let err = format!(
            "{:#}",
            login
                .env(&dir.0, Path::new("/nh"), TIMEOUT)
                .await
                .unwrap_err()
        );
        assert!(
            err.contains("printed no environment") && err.contains("Unknown command"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn a_missing_shell_an_exotic_shell_and_a_missing_directory_fail_clearly() {
        let dir = scratch();
        let login = |shell: &str| LoginShell {
            shell: shell.into(),
            user: "tester".into(),
            home: dir.0.as_os_str().into(),
        };
        let fail = |login: LoginShell, cwd: PathBuf| async move {
            format!(
                "{:#}",
                login
                    .env(&cwd, Path::new("/nh"), TIMEOUT)
                    .await
                    .unwrap_err()
            )
        };

        let err = fail(login("/nonexistent/zsh"), dir.0.clone()).await;
        assert!(
            err.contains("/nonexistent/zsh") && err.contains("starting it"),
            "{err}"
        );
        let err = fail(login("/bin/tcsh"), dir.0.clone()).await;
        assert!(err.contains("unsupported login shell /bin/tcsh"), "{err}");
        let err = fail(login("/bin/zsh"), dir.0.join("gone")).await;
        assert!(err.contains("gone is not a directory"), "{err}");
    }

    #[test]
    fn the_passwd_entry_names_this_users_shell() {
        let login = LoginShell::current().unwrap();
        assert!(login.shell.is_absolute(), "{login:?}");
        assert!(!login.user.is_empty());
    }

    #[test]
    fn parsing_needs_both_markers() {
        assert_eq!(
            parse(b"\0NUDGE-ENV-BEGIN\0A=1\0B=\0NUDGE-ENV-END\0")
                .unwrap()
                .len(),
            2
        );
        assert!(parse(b"\0NUDGE-ENV-BEGIN\0A=1\0").is_none(), "cut off");
        assert!(parse(b"A=1\0NUDGE-ENV-END\0").is_none(), "no begin");
        assert!(parse(b"\0NUDGE-ENV-BEGIN\0junk\0NUDGE-ENV-END\0").is_none());
    }
}

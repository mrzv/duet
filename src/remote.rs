#[cfg(unix)]
use std::convert::TryFrom;
use std::path::Path;
use std::process::{ExitStatus, Stdio};

use color_eyre::eyre::{eyre, Result, WrapErr};
use openssh::{RemoteChild, Session};
use tokio::process::{Child, Command as TokioCommand};

use crate::rpc::Client;
use crate::transport::{startup_timeout, Transport};

pub(crate) fn parse_remote(remote: &String) -> Result<(String, Option<String>, String)> {
    let elements: Vec<&str> = remote.split_whitespace().collect();
    if elements.is_empty() {
        return Err(eyre!("remote profile entry is empty"));
    }
    let (remote_server, i) = if elements[0] == "ssh" {
        if elements.len() < 3 {
            return Err(eyre!(
                "ssh remote must have the form `ssh <server> [duet-command] <base-path>`"
            ));
        }
        (Some(elements[1].to_string()), 2)
    } else {
        (None, 0)
    };
    let (remote_cmd, remote_base, i) = if i == elements.len() - 1 {
        ("duet".to_string(), elements[i].to_string(), i + 1)
    } else {
        (elements[i].to_string(), elements[i + 1].to_string(), i + 2)
    };
    if i < elements.len() {
        Err(eyre!(
            "couldn't parse remote profile entry; remote commands and paths containing spaces are not supported"
        ))
    } else {
        Ok((remote_base, remote_server, remote_cmd))
    }
}

pub(crate) enum Server<'a> {
    Local(Child),
    Remote(RemoteChild<'a>),
}

impl Server<'_> {
    #[cfg(unix)]
    pub(crate) fn local_process_group(&self) -> Option<i32> {
        match self {
            Server::Local(server) => server.id().and_then(|id| i32::try_from(id).ok()),
            Server::Remote(_) => None,
        }
    }

    async fn stop(self) {
        match self {
            Server::Local(mut child) => {
                // The command may be a script that has started other processes.
                #[cfg(unix)]
                if let Some(group) = child.id().and_then(|id| i32::try_from(id).ok()) {
                    unsafe { libc::kill(-group, libc::SIGKILL) };
                }
                if let Err(error) = child.kill().await {
                    log::warn!("failed to stop the local duet server: {error}");
                }
            }
            Server::Remote(child) => {
                // Closing the session hangs up the remote command.
                if let Err(error) = child.disconnect().await {
                    log::warn!("failed to disconnect from the remote duet server: {error}");
                }
            }
        }
    }

    pub(crate) async fn wait(self) -> Result<ExitStatus> {
        match self {
            Server::Local(mut server) => server
                .wait()
                .await
                .wrap_err("failed to wait for local duet server"),
            Server::Remote(server) => server
                .wait()
                .await
                .wrap_err("failed to wait for remote duet server over SSH"),
        }
    }
}

pub(crate) async fn launch_server<'a>(
    session: &'a Option<Session>,
    cmd: String,
    server_log: &Path,
) -> Result<Server<'a>> {
    if let Some(session) = session {
        let server = session
            .command(&cmd)
            .arg("--server")
            .stdin(openssh::process::Stdio::piped())
            .stdout(openssh::process::Stdio::piped())
            .stderr(openssh::process::Stdio::inherit())
            .spawn()
            .await
            .wrap_err_with(|| format!("failed to launch remote duet server `{}` over SSH", cmd))?;

        log::trace!("launched remote server");

        Ok(Server::Remote(server))
    } else {
        let cmd = crate::full(&cmd)
            .map_err(|e| eyre!("failed to expand local server command {}: {}", cmd, e))?
            .to_string_lossy()
            .to_string();
        let mut command = TokioCommand::new(&cmd);
        command
            .arg("--server")
            .env(crate::rpc::SERVER_LOG_ENV, server_log)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true);
        #[cfg(unix)]
        command.process_group(0);
        let server = command.spawn().wrap_err_with(|| {
            format!(
                "failed to launch local duet server `{}`; server log: {}",
                cmd,
                server_log.display()
            )
        })?;

        log::trace!("launched local server");

        Ok(Server::Local(server))
    }
}

/// Connect to the server, which has just been launched. Unless that succeeds, the
/// server is stopped: a command that is not Duet may never exit on its own.
pub(crate) async fn connect(mut server: Server<'_>) -> Result<(Client, Server<'_>)> {
    let transport = match &mut server {
        Server::Local(child) => {
            let stdin = child
                .stdin
                .take()
                .ok_or_else(|| eyre!("failed to open local server stdin"))?;
            let stdout = child
                .stdout
                .take()
                .ok_or_else(|| eyre!("failed to open local server stdout"))?;
            Transport::connect(stdout, stdin, startup_timeout()).await
        }
        Server::Remote(child) => {
            let stdin = child
                .stdin()
                .take()
                .ok_or_else(|| eyre!("failed to open remote server stdin"))?;
            let stdout = child
                .stdout()
                .take()
                .ok_or_else(|| eyre!("failed to open remote server stdout"))?;
            Transport::connect(stdout, stdin, startup_timeout()).await
        }
    };
    match transport {
        Ok(transport) => Ok((Client::new(transport), server)),
        Err(error) => {
            server.stop().await;
            Err(error.into())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_remote_base_with_default_command() {
        let (base, server, cmd) = parse_remote(&"/remote/base".to_string()).unwrap();

        assert_eq!(base, "/remote/base");
        assert_eq!(server, None);
        assert_eq!(cmd, "duet");
    }

    #[test]
    fn parses_remote_command_and_base() {
        let (base, server, cmd) = parse_remote(&"/bin/duet /remote/base".to_string()).unwrap();

        assert_eq!(base, "/remote/base");
        assert_eq!(server, None);
        assert_eq!(cmd, "/bin/duet");
    }

    #[test]
    fn parses_ssh_remote() {
        let (base, server, cmd) =
            parse_remote(&"ssh example.com /bin/duet /remote/base".to_string()).unwrap();

        assert_eq!(base, "/remote/base");
        assert_eq!(server, Some("example.com".to_string()));
        assert_eq!(cmd, "/bin/duet");
    }

    #[test]
    fn rejects_incomplete_ssh_remote() {
        let error = parse_remote(&"ssh example.com".to_string())
            .unwrap_err()
            .to_string();

        assert!(error.contains("ssh <server>"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn local_server_has_its_own_process_group_and_can_be_waited_on() {
        use std::io::Write;
        use std::os::unix::fs::PermissionsExt;

        let mut command = tempfile::NamedTempFile::new().unwrap();
        command
            .write_all(b"#!/bin/sh\nread ignored || true\n")
            .unwrap();
        command.flush().unwrap();
        command
            .as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o700))
            .unwrap();
        // Linux refuses to execute a file that is still open for writing (ETXTBSY).
        let script = command.into_temp_path();
        let command = script.to_string_lossy().to_string();
        let mut server = launch_server(&None, command, Path::new("/dev/null"))
            .await
            .unwrap();

        let child_pid = match &mut server {
            Server::Local(child) => child.id().unwrap() as libc::pid_t,
            Server::Remote(_) => unreachable!(),
        };
        assert_eq!(unsafe { libc::getpgid(child_pid) }, child_pid);
        assert_ne!(unsafe { libc::getpgrp() }, child_pid);

        let status = server.wait().await.unwrap();
        assert!(status.success());
    }
}

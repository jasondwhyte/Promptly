//! Run one command on a host and collect what it printed, for snippets
//! run on many hosts at once. No pty: the output is what a script would
//! see, and the command cannot ask questions.

use std::sync::Arc;
use std::time::Duration;

use russh::ChannelMsg;

use crate::connect::{connect_handle, ConnectError, ConnectParams, Prompter};
use crate::hostkey::KnownHosts;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecOutput {
    /// Standard output and standard error, in the order they arrived. Only
    /// the end of it, under a line that says so, when there was a lot.
    pub output: String,
    /// The command's exit code, when the server reported one.
    pub exit_code: Option<i32>,
    /// The command was still running when `timeout` passed; `output` holds
    /// what it had printed by then.
    pub timed_out: bool,
}

/// How much of a command's output is kept. A command that prints without
/// end runs on until its time is up, but must not fill the memory.
const OUTPUT_KEPT: usize = 1 << 20;

/// The end of what a command printed.
struct Tail {
    kept: Vec<u8>,
    limit: usize,
    cut: bool,
}

impl Tail {
    fn new(limit: usize) -> Self {
        Self {
            kept: Vec::new(),
            limit,
            cut: false,
        }
    }

    fn push(&mut self, data: &[u8]) {
        self.kept.extend_from_slice(data);
        // Only once in a while: every time would move all of it for each packet.
        if self.kept.len() > 2 * self.limit {
            self.trim();
        }
    }

    fn trim(&mut self) {
        if self.kept.len() > self.limit {
            self.kept.drain(..self.kept.len() - self.limit);
            self.cut = true;
        }
    }

    fn into_text(mut self) -> String {
        self.trim();
        if !self.cut {
            return String::from_utf8_lossy(&self.kept).into_owned();
        }
        // From a whole line on, unless the line cut in two is so long that
        // most of what was kept would go with it.
        let start = self
            .kept
            .iter()
            .take(self.limit / 2)
            .position(|b| *b == b'\n')
            .map_or(0, |i| i + 1);
        format!(
            "[The start is left out: there was more than {} KB of output.]\n{}",
            self.limit / 1024,
            String::from_utf8_lossy(&self.kept[start..])
        )
    }
}

/// Connect, run `command`, and return its output once it ends or
/// `timeout` passes. The connection is closed either way.
pub async fn exec(
    params: &ConnectParams,
    prompter: Arc<dyn Prompter>,
    known_hosts: Arc<dyn KnownHosts>,
    command: &str,
    timeout: Duration,
) -> Result<ExecOutput, ConnectError> {
    let connection = connect_handle(params, prompter, known_hosts).await?;
    let mut channel = connection.open_session().await?;
    for (name, value) in &params.env {
        let _ = channel.set_env(false, name.clone(), value.clone()).await;
    }
    channel.exec(true, command.as_bytes().to_vec()).await?;

    let mut output = Tail::new(OUTPUT_KEPT);
    let mut exit_code = None;
    let mut refused = false;
    let collect = async {
        while let Some(msg) = channel.wait().await {
            match msg {
                ChannelMsg::Data { data } | ChannelMsg::ExtendedData { data, .. } => {
                    output.push(&data);
                }
                ChannelMsg::ExitStatus { exit_status } => exit_code = Some(exit_status as i32),
                // The only thing asked for with an answer was to run it.
                ChannelMsg::Failure => {
                    refused = true;
                    break;
                }
                ChannelMsg::Close => break,
                _ => {}
            }
        }
    };
    let timed_out = tokio::time::timeout(timeout, collect).await.is_err();
    let _ = channel.close().await;
    connection.disconnect().await;
    if refused {
        return Err(ConnectError::ShellRefused { command: true });
    }
    Ok(ExecOutput {
        output: output.into_text(),
        exit_code,
        timed_out,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connect::AuthMethod;
    use crate::hostkey::FileKnownHosts;
    use crate::sftp::QuietPrompter;
    use crate::Endpoint;
    use promptly_term::TermSize;

    fn test_server() -> Option<(Endpoint, String)> {
        let spec = std::env::var("PROMPTLY_TEST_SSH").ok()?;
        let (cred, hostport) = spec.rsplit_once('@')?;
        let (user, password) = cred.split_once(':')?;
        let endpoint = Endpoint::parse(&format!("{user}@{hostport}")).ok()?;
        Some((endpoint, password.to_string()))
    }

    /// A known-hosts store that already trusts the test server, as a saved
    /// host would after one terminal session.
    fn trusting_store(label: &str) -> Arc<FileKnownHosts> {
        let dir =
            std::env::temp_dir().join(format!("promptly-exec-test-{}-{label}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        Arc::new(FileKnownHosts::new(vec![], dir.join("known_hosts")))
    }

    fn run(port: u16, command: &str) -> Result<ExecOutput, ConnectError> {
        let endpoint = Endpoint::parse(&format!("me@127.0.0.1:{port}")).unwrap();
        let params = ConnectParams::new(endpoint, AuthMethod::Interactive, TermSize::default());
        crate::runtime().block_on(exec(
            &params,
            Arc::new(QuietPrompter),
            Arc::new(crate::testing::TrustAny),
            command,
            Duration::from_secs(20),
        ))
    }

    #[test]
    fn a_refused_command_is_said_at_once() {
        let result = run(crate::testing::picky_server(), "refused");
        assert!(matches!(
            result,
            Err(ConnectError::ShellRefused { command: true })
        ));
    }

    #[test]
    fn only_the_end_of_a_lot_of_output_is_kept() {
        let out = run(crate::testing::picky_server(), "flood").unwrap();
        assert_eq!((out.exit_code, out.timed_out), (Some(0), false));
        assert!(
            out.output.len() <= OUTPUT_KEPT + 100,
            "{}",
            out.output.len()
        );
        let mut lines = out.output.lines();
        assert_eq!(
            lines.next(),
            Some("[The start is left out: there was more than 1024 KB of output.]")
        );
        assert_eq!(lines.next().map(str::len), Some("line 0000000000".len()));
        assert_eq!(lines.last(), Some("line 0000196607"));

        // What fits is left as it is.
        let mut tail = Tail::new(4);
        tail.push(b"ab");
        tail.push(b"cd");
        assert_eq!(tail.into_text(), "abcd");
    }

    #[test]
    fn the_end_of_one_very_long_line_is_kept() {
        for end in ["\n", "\ndone\n", ""] {
            let mut tail = Tail::new(1024);
            tail.push(&[b'x'; 3000]);
            tail.push(end.as_bytes());
            let text = tail.into_text();
            let (note, kept) = text.split_once('\n').unwrap();
            assert!(note.starts_with("[The start is left out"), "{note}");
            assert_eq!(kept.len(), 1024);
            assert!(kept.starts_with('x') && kept.ends_with(end));
        }
    }

    #[test]
    fn exec_collects_output_and_exit_code() {
        let Some((endpoint, password)) = test_server() else {
            return;
        };
        let params = ConnectParams::new(
            endpoint,
            AuthMethod::Password {
                password: Some(password),
            },
            TermSize::default(),
        );
        // First with an empty store: a quiet prompter cannot trust a new key.
        let err = crate::runtime()
            .block_on(exec(
                &params,
                Arc::new(QuietPrompter),
                trusting_store("fresh"),
                "true",
                Duration::from_secs(10),
            ))
            .expect_err("an unknown host key is refused unattended");
        assert!(
            matches!(err, ConnectError::HostKeyRejected { changed: false }),
            "{err}"
        );

        // Then with the key learnt, the way a terminal session leaves it.
        struct Trusting;
        impl Prompter for Trusting {
            fn progress(&self, _: crate::ConnectStep) {}
            fn confirm_host_key(
                &self,
                _: crate::HostKeyInfo,
                _: crate::HostKeyStatus,
            ) -> crate::connect::BoxFuture<'_, bool> {
                Box::pin(async { true })
            }
            fn ask_secret(&self, _: String) -> crate::connect::BoxFuture<'_, Option<String>> {
                Box::pin(async { None })
            }
            fn ask_keyboard_interactive(
                &self,
                _: String,
                _: String,
                _: Vec<crate::KeyboardPrompt>,
            ) -> crate::connect::BoxFuture<'_, Option<Vec<String>>> {
                Box::pin(async { None })
            }
        }
        let out = crate::runtime()
            .block_on(exec(
                &params,
                Arc::new(Trusting),
                trusting_store("learnt"),
                "echo out-$((6*7)); echo err-part 1>&2; exit 3",
                Duration::from_secs(10),
            ))
            .expect("exec");
        assert!(out.output.contains("out-42"), "{out:?}");
        assert!(out.output.contains("err-part"), "{out:?}");
        assert_eq!(out.exit_code, Some(3));
        assert!(!out.timed_out);

        let slow = crate::runtime()
            .block_on(exec(
                &params,
                Arc::new(Trusting),
                trusting_store("slow"),
                "echo started; sleep 5; echo never",
                Duration::from_secs(1),
            ))
            .expect("exec");
        assert!(slow.timed_out);
        assert!(slow.output.contains("started"), "{slow:?}");
        assert!(!slow.output.contains("never"));
    }
}

//! Own process signals before embedded evaluators can install their handlers.
use anyhow::{Context, Result};
use std::sync::Arc;
use tokio::sync::Notify;

pub(super) struct ShutdownSignal(Arc<Notify>);

impl ShutdownSignal {
    pub fn install() -> Result<Self> {
        let wake = Arc::new(Notify::new());
        let handler = wake.clone();
        // GammaLoop uses the same ctrlc registry and ignores MultipleHandlers.
        // Registering here first prevents it from replacing Tokio/OS handlers
        // later, including SIGTERM and SIGHUP enabled by `termination`.
        ctrlc::set_handler(move || handler.notify_one())
            .context("failed to acquire service shutdown signal ownership")?;
        Ok(Self(wake))
    }

    pub async fn recv(&self) {
        // notify_one retains a permit even during startup or a long drain tick.
        self.0.notified().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{process::Command, time::Duration};

    #[test]
    fn shutdown_signals_survive_embedded_evaluator_initialization() {
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "cli::shutdown_signal::tests::isolated_signal_child",
                "--nocapture",
            ])
            .env("GAMMABOARD_SIGNAL_TEST_CHILD", "1")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("all shutdown signals received"));
    }

    // Signal handlers are process-global: never install or send signals in the
    // shared test runner. This entry point is invoked only by the test above.
    #[test]
    fn isolated_signal_child() {
        if std::env::var_os("GAMMABOARD_SIGNAL_TEST_CHILD").is_none() {
            return;
        }
        let shutdown = ShutdownSignal::install().unwrap();
        assert_eq!(unsafe { libc::kill(libc::getpid(), libc::SIGINT) }, 0);
        std::thread::sleep(Duration::from_millis(50));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            tokio::time::timeout(Duration::from_secs(2), shutdown.recv())
                .await
                .unwrap();
            #[cfg(feature = "gammaloop")]
            gammalooprs::set_interrupt_handler();
            for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
                assert_eq!(unsafe { libc::kill(libc::getpid(), signal) }, 0);
                tokio::time::timeout(Duration::from_secs(2), shutdown.recv())
                    .await
                    .unwrap();
            }
        });
        println!("all shutdown signals received");
    }
}

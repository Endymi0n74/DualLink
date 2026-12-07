//! Lancement de processus externes borné dans le temps.
//!
//! Tous les outils appelés (PowerShell, `ping.exe`, `route.exe`, `adb.exe`)
//! peuvent se bloquer: `Command::output()` attend alors indéfiniment et fige
//! le tick de monitoring. Le délai, la fenêtre masquée et le kill sont
//! implémentés ici une seule fois, pas dans chaque appelant.

use std::io;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

/// Drapeau Windows: le processus enfant s'exécute sans fenêtre de console.
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Intervalle de scrutation de la fin du processus.
const POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Échec d'un lancement de processus.
#[derive(Debug)]
pub enum RunError {
    /// Le binaire n'a pas pu démarrer (absent, droits, chemin invalide).
    Spawn(io::Error),
    /// Le délai est dépassé: processus tué, sortie abandonnée.
    Timeout,
    /// Le processus a tourné mais sa sortie n'a pas pu être récupérée.
    Wait(io::Error),
}

impl std::fmt::Display for RunError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Spawn(e) | Self::Wait(e) => write!(f, "{e}"),
            Self::Timeout => write!(f, "délai dépassé"),
        }
    }
}

/// Exécute `program` sans fenêtre de console, tué au-delà de `timeout`.
///
/// `Err(RunError::Timeout)` signifie que le processus a été tué: sa sortie
/// n'est pas récupérée, un `wait` après kill pouvant ne jamais revenir.
pub fn run_hidden(program: &str, args: &[&str], timeout: Duration) -> Result<Output, RunError> {
    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(CREATE_NO_WINDOW);
    }

    let mut child = command.spawn().map_err(RunError::Spawn)?;
    let deadline = Instant::now() + timeout;

    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    return Err(RunError::Timeout);
                }
                std::thread::sleep(POLL_INTERVAL);
            }
            Err(e) => return Err(RunError::Wait(e)),
        }
    }

    child.wait_with_output().map_err(RunError::Wait)
}

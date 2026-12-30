//! Transport recovery is driven by explicit failures and commands, not elapsed time.
use std::io::ErrorKind;

use super::ServerLabel;

#[derive(Clone, Debug)]
pub struct ReconnectPolicy {
    /// Bound consecutive automatic attempts after actual errors. A new explicit
    /// connect command can reopen work; silence is never a failure.
    pub max_consecutive_failures: u32,
}

impl Default for ReconnectPolicy {
    fn default() -> Self {
        Self {
            max_consecutive_failures: 3,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum DisconnectReason {
    /// Address resolution or transport setup failed.
    ConnectFailed(ErrorKind),
    /// The remote peer closed the stream.
    PeerClosed,
    /// Reading or writing failed on an established transport.
    Transport(ErrorKind),
    /// A plugin-defined code, scoped to the network label.
    Protocol(u32),
    /// An explicit command stopped or replaced this attempt.
    Requested,
    /// The entire client is stopping.
    Shutdown,
    /// A local configuration, framing or plugin operation failed.
    LocalError,
}

impl DisconnectReason {
    pub fn is_transient(&self) -> bool {
        use ErrorKind::*;
        // DNS lookup errors can have platform-specific kinds. A failed
        // connect should retry unless the endpoint or operation is invalid.
        if let Self::ConnectFailed(kind) = self {
            return !matches!(
                kind,
                InvalidInput | InvalidData | PermissionDenied | Unsupported
            );
        }
        matches!(
            self,
            Self::PeerClosed
                | Self::Transport(
                    ConnectionRefused
                        | ConnectionAborted
                        | ConnectionReset
                        | NotConnected
                        | TimedOut
                        | UnexpectedEof
                        | BrokenPipe
                        | Interrupted
                        | AddrNotAvailable
                        | NetworkDown
                        | NetworkUnreachable
                        | HostUnreachable
                        | WouldBlock
                )
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum RecoveryAction {
    /// Wait for a new explicit command. The receiver stays alive.
    Stop,
    /// Retry the most recent address after an explicit recoverable failure.
    Retry,
    /// Resume another label after an explicit recoverable failure.
    RestartFrom(ServerLabel),
}

#[cfg(test)]
mod tests;

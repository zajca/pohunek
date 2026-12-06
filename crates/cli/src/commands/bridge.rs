//! `pohunek bridge`: forward this process's standard streams to the local
//! daemon's owner-only Unix socket.
//!
//! The command is the remote side of an SSH host: the client runs
//! `ssh -o BatchMode=yes <host> pohunek bridge`, and every byte the client
//! writes to the SSH channel is written here to the daemon socket, and every
//! daemon byte is written back to the channel. The daemon therefore accepts an
//! ordinary local owner connection, so no authentication mode, wire verb or
//! listener is added.
//!
//! The whole connection is one byte pipe: a control connection carries
//! newline-delimited requests and replies, and an attach connection writes the
//! daemon's attach prelude first and then raw terminal bytes. The bridge does
//! not read, parse or rewrite any of it.
//!
//! Fail closed: when the socket is missing, unsafe or refuses the connection,
//! the bridge reports the daemon-unreachable error the CLI already uses and
//! forwards nothing.

use tokio::io::AsyncWriteExt as _;

use pohunek_client::{ClientOptions, OriginSource, RawStream};

use crate::error::CliError;
use crate::paths::Paths;

/// Forward standard input to the daemon socket and the socket to standard
/// output until both directions end.
///
/// # Errors
///
/// Returns [`CliError::DaemonUnreachable`] (through the SDK mapping) when the
/// local socket cannot be opened, and [`CliError::Io`] when a stream fails
/// while it is forwarded.
pub(crate) async fn run(paths: &Paths) -> Result<(), CliError> {
    // The bridge is a transport, not a request origin: it must not attribute
    // the remote caller's work to a session of its own.
    let options = ClientOptions::default().with_origin_source(OriginSource::Omitted);
    let stream = pohunek_client::connect_raw_local_with_options(&paths.socket, options)
        .await
        .map_err(crate::client::map_connect_error)?;
    let RawStream::Local(socket) = stream else {
        return Err(CliError::Client(pohunek_client::ClientError::Framing(
            "a local daemon connection did not yield a Unix socket".to_owned(),
        )));
    };
    let (mut socket_read, mut socket_write) = socket.into_split();
    let mut stdin = tokio::io::stdin();
    let mut stdout = tokio::io::stdout();

    let input = async {
        let copied = tokio::io::copy(&mut stdin, &mut socket_write).await;
        // Standard input ended, so the caller will send nothing more: half-close
        // the socket so the daemon sees the end of the connection it was given.
        let _ = socket_write.shutdown().await;
        copied
    };
    let output = async {
        let copied = tokio::io::copy(&mut socket_read, &mut stdout).await;
        let _ = stdout.flush().await;
        copied
    };
    tokio::pin!(input, output);
    tokio::select! {
        copied = &mut input => {
            copied?;
            // The caller closed its side; forward what the daemon still sends
            // until it closes too, so no tail of the stream is dropped.
            output.await?;
        }
        copied = &mut output => {
            // The daemon closed the connection; the caller cannot send anything
            // it would read, so the bridge ends here.
            copied?;
        }
    }
    Ok(())
}

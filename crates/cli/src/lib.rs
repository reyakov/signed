//! Shared by the `si` command and the `git-remote-nostr` helper.

use std::path::Path;

use anyhow::{Context as _, bail};
use gpui::{App, AsyncApp, Entity, Subscription};
use nostr::prelude::{PublicKey, RelayUrl};
use signed_core::{Announcement, RepoAddr};
use signed_state::{Backend, BackendEvent};

/// How the device is signed in once its stored credential was read.
pub enum Identity {
    SignedIn(PublicKey),
    PassphraseRequired,
    SignedOut,
}

/// Opens the stores shared with the desktop app and starts forwarding the backend events.
pub fn open(
    cx: &mut AsyncApp,
) -> anyhow::Result<(Entity<Backend>, flume::Receiver<BackendEvent>, Subscription)> {
    cx.update(signed_state::init)?;

    let backend = cx.update(|cx| Backend::global(cx));
    let (sender, receiver) = flume::unbounded();
    // The returned subscription keeps the forwarding alive; dropping it ends it.
    let subscription = cx.subscribe(&backend, move |_, event: &BackendEvent, _| {
        // Sending fails only once the command stopped listening.
        sender.send(event.clone()).ok();
    });

    Ok((backend, receiver, subscription))
}

/// Waits for the next backend event.
pub async fn next_event(receiver: &flume::Receiver<BackendEvent>) -> anyhow::Result<BackendEvent> {
    Ok(receiver.recv_async().await?)
}

/// The public key of the restored signer.
pub fn current_user(backend: &Entity<Backend>, cx: &App) -> anyhow::Result<PublicKey> {
    backend
        .read(cx)
        .current_user()
        .context("the signer changed without an identity")
}

/// Waits for the stored credential to be read.
pub async fn restore(
    backend: &Entity<Backend>,
    receiver: &flume::Receiver<BackendEvent>,
    cx: &AsyncApp,
) -> anyhow::Result<Identity> {
    let mut failure = None;

    loop {
        match next_event(receiver).await? {
            BackendEvent::SignerChanged => {
                return Ok(Identity::SignedIn(
                    cx.update(|cx| current_user(backend, cx))?,
                ));
            }
            BackendEvent::PassphraseRequired => return Ok(Identity::PassphraseRequired),
            BackendEvent::SignerRequired => {
                // A failed read is reported first, then the signed-out state.
                if let Some(message) = failure {
                    bail!("{message}");
                }

                return Ok(Identity::SignedOut);
            }
            BackendEvent::Error(message) => failure = Some(message),
            _ => {}
        }
    }
}

async fn current_identity(
    backend: &Entity<Backend>,
    receiver: &flume::Receiver<BackendEvent>,
    cx: &AsyncApp,
) -> anyhow::Result<Identity> {
    let (user, passphrase_required, restored) = cx.update(|cx| {
        let backend = backend.read(cx);
        (
            backend.current_user(),
            backend.passphrase_required(),
            backend.session_restored(),
        )
    });

    if let Some(public_key) = user {
        return Ok(Identity::SignedIn(public_key));
    }

    if passphrase_required {
        return Ok(Identity::PassphraseRequired);
    }

    if restored {
        return Ok(Identity::SignedOut);
    }

    restore(backend, receiver, cx).await
}

/// Restores a stored identity if available without prompting interactively for a passphrase.
pub async fn try_restore_user(
    backend: &Entity<Backend>,
    receiver: &flume::Receiver<BackendEvent>,
    passphrase_file: Option<&Path>,
    cx: &mut AsyncApp,
) -> anyhow::Result<Option<PublicKey>> {
    match current_identity(backend, receiver, cx).await? {
        Identity::SignedIn(public_key) => Ok(Some(public_key)),
        Identity::PassphraseRequired => {
            let Some(path) = passphrase_file else {
                return Ok(None);
            };

            let passphrase = read_passphrase(Some(path))?;
            let public_key = backend
                .update(cx, |backend, cx| {
                    backend.restore_with_passphrase(&passphrase, cx)
                })
                .await?;

            Ok(Some(public_key))
        }
        Identity::SignedOut => Ok(None),
    }
}

/// Unlocks the identity the desktop app stored on this device.
pub async fn sign_in(
    backend: &Entity<Backend>,
    receiver: &flume::Receiver<BackendEvent>,
    passphrase_file: Option<&Path>,
    cx: &mut AsyncApp,
) -> anyhow::Result<PublicKey> {
    match current_identity(backend, receiver, cx).await? {
        Identity::SignedIn(public_key) => Ok(public_key),
        Identity::PassphraseRequired => {
            let passphrase = read_passphrase(passphrase_file)?;
            backend
                .update(cx, |backend, cx| {
                    backend.restore_with_passphrase(&passphrase, cx)
                })
                .await
        }
        Identity::SignedOut => {
            bail!("no identity on this device; sign in with the desktop app first")
        }
    }
}

/// Reads a repository's announcement and announced default branch, or `None` when no relay announces it.
pub async fn load_announcement(
    backend: &Entity<Backend>,
    addr: &RepoAddr,
    relay_hints: &[RelayUrl],
    cx: &AsyncApp,
) -> anyhow::Result<Option<(Announcement, Option<String>)>> {
    let addr = addr.clone();
    let relay_hints = relay_hints.to_vec();

    backend
        .read_with(cx, |backend, cx| {
            backend.load_announcement(addr, relay_hints, cx)
        })
        .await
}

/// Reads one line from a file, without its line ending.
pub fn read_line(path: &Path) -> anyhow::Result<String> {
    let line = std::fs::read_to_string(path)?;
    Ok(line.trim_end_matches(['\r', '\n']).to_owned())
}

/// Reads the passphrase from `path`, or from the terminal without echoing it.
pub fn read_passphrase(path: Option<&Path>) -> anyhow::Result<String> {
    match path {
        Some(path) => read_line(path),
        None => Ok(rpassword::prompt_password("Passphrase: ")?),
    }
}

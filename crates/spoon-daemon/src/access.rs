//! The single gate every D-Bus method call passes through.
//!
//! Any caller on the session bus is accepted, like most session services.
//! Because every method calls [`check`], callers can later be limited to the
//! Spoon UI without changing the API.

use zbus::message::Header;

use crate::update::{self, Working};

/// The daemon isn't replaced for as long as the caller keeps the result.
pub fn check(header: &Header<'_>) -> zbus::fdo::Result<Working> {
    tracing::trace!(sender = ?header.sender(), member = ?header.member(), "D-Bus call");
    Ok(update::working())
}

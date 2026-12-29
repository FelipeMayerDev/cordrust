//! Host-side authorization and gamepad lifetime for Go Live.
//! The caller supplies authenticated transport identities and current gateway state.

use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};
use uuid::Uuid;

pub mod pairing;
pub mod protocol;

const INVITE_TTL: Duration = Duration::from_secs(30);
/// A guest quiet for this long holds nothing down any more.
const QUIET: Duration = Duration::from_millis(750);
/// A guest quiet for this long is gone. Until then a network hiccup, or either side's window hanging, costs only the
/// buttons held.
const INPUT_TTL: Duration = Duration::from_secs(5);

/// Assigned by the authenticated transport, never decoded from an input message.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Peer {
    pub account: u64,
    pub connection: Uuid,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CallBinding {
    pub channel: u64,
    pub host_voice_session: String,
    pub guest_voice_session: String,
    pub publication: Uuid,
}

/// A complete snapshot. This schema has no keyboard, mouse, or system shortcuts.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Gamepad {
    pub buttons: u16,
    pub sticks: [i16; 4],
    pub triggers: [u8; 2],
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum GuestMessage {
    Accept {
        invite: Uuid,
    },
    Decline {
        invite: Uuid,
    },
    State {
        invite: Uuid,
        sequence: u64,
        gamepad: Gamepad,
    },
    Revoke {
        invite: Uuid,
    },
}

impl GuestMessage {
    fn invite(self) -> Uuid {
        match self {
            Self::Accept { invite }
            | Self::Decline { invite }
            | Self::State { invite, .. }
            | Self::Revoke { invite } => invite,
        }
    }
}

/// Owns only the remote virtual gamepad. Dropping the device must remove it even
/// when the transport or a neutral report fails.
pub trait VirtualGamepad {
    type Error;

    fn submit(&mut self, state: Gamepad) -> Result<(), Self::Error>;
}

enum Phase<D> {
    Pending,
    Active {
        output: D,
        last_sequence: Option<u64>,
        /// When the buttons are let go; `None` while nothing is held.
        release: Option<Instant>,
    },
    Ended,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Outcome {
    Accepted,
    Applied,
    Ended,
    Ignored,
}

pub struct HostGrant<D: VirtualGamepad> {
    invite: Uuid,
    guest: Peer,
    binding: CallBinding,
    phase: Phase<D>,
    deadline: Instant,
}

impl<D: VirtualGamepad> HostGrant<D> {
    /// Create a grant only for the connection just confirmed by both people. The caller must obtain `account`
    /// from the selected, currently observed call member and obtain `observed` from current gateway state.
    /// This does not replace the host's explicit consent to create a system-wide virtual device.
    pub fn offer_verified(
        verified: pairing::Verified,
        account: u64,
        observed: &CallBinding,
        now: Instant,
    ) -> Option<Self> {
        let transcript = verified.transcript();
        if !verified.valid_at(now)
            || verified.local_identity() != transcript.host_identity
            || &transcript.binding != observed
            || account == 0
        {
            return None;
        }
        let connection =
            Uuid::parse_str(transcript.guest_identity.strip_prefix("controller-")?).ok()?;
        if connection.is_nil() {
            return None;
        }
        Some(Self::offer(
            Peer {
                account,
                connection,
            },
            observed.clone(),
            now,
        ))
    }

    /// Call only after the host explicitly confirms system-wide device visibility.
    pub fn offer(guest: Peer, binding: CallBinding, now: Instant) -> Self {
        Self {
            invite: Uuid::new_v4(),
            guest,
            binding,
            phase: Phase::Pending,
            deadline: now + INVITE_TTL,
        }
    }

    pub fn invitation(&self) -> Uuid {
        self.invite
    }

    pub fn ended(&self) -> bool {
        matches!(self.phase, Phase::Ended)
    }

    /// Pass None when current membership, observation, or the host publication
    /// cannot be verified. Drive this on an independent timer and on lifecycle changes.
    pub fn check(&mut self, now: Instant, observed: Option<&CallBinding>) {
        self.expire(now, observed);
        if let Phase::Active { output, release, .. } = &mut self.phase
            && release.is_some_and(|at| now >= at)
        {
            *release = None;
            if output.submit(Gamepad::default()).is_err() {
                self.revoke();
            }
        }
    }

    fn expire(&mut self, now: Instant, observed: Option<&CallBinding>) {
        if now >= self.deadline || observed != Some(&self.binding) {
            self.revoke();
        }
    }

    pub fn receive(
        &mut self,
        now: Instant,
        observed: Option<&CallBinding>,
        sender: Peer,
        message: GuestMessage,
        open_output: impl FnOnce() -> Result<D, D::Error>,
    ) -> Result<Outcome, D::Error> {
        self.expire(now, observed);
        if sender != self.guest || message.invite() != self.invite {
            return Ok(Outcome::Ignored);
        }

        match (&mut self.phase, message) {
            (Phase::Pending, GuestMessage::Accept { .. }) => {
                self.phase = Phase::Ended;
                let mut output = open_output()?;
                output.submit(Gamepad::default())?;
                self.phase = Phase::Active {
                    output,
                    last_sequence: None,
                    release: None,
                };
                self.deadline = now + INPUT_TTL;
                Ok(Outcome::Accepted)
            }
            (Phase::Pending, GuestMessage::Decline { .. })
            | (Phase::Pending | Phase::Active { .. }, GuestMessage::Revoke { .. }) => {
                self.revoke();
                Ok(Outcome::Ended)
            }
            (
                Phase::Active {
                    output,
                    last_sequence,
                    release,
                },
                GuestMessage::State {
                    sequence, gamepad, ..
                },
            ) if last_sequence.is_none_or(|last| sequence > last) => {
                if let Err(error) = output.submit(gamepad) {
                    self.revoke();
                    return Err(error);
                }
                *last_sequence = Some(sequence);
                *release = Some(now + QUIET);
                self.deadline = now + INPUT_TTL;
                Ok(Outcome::Applied)
            }
            _ => Ok(Outcome::Ignored),
        }
    }

    pub fn revoke(&mut self) {
        if let Phase::Active { mut output, .. } = std::mem::replace(&mut self.phase, Phase::Ended) {
            let _ = output.submit(Gamepad::default());
        }
    }
}

impl<D: VirtualGamepad> Drop for HostGrant<D> {
    fn drop(&mut self) {
        self.revoke();
    }
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
pub mod devices;

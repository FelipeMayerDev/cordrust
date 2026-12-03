//! Messages carried on a directed LiveKit controller data channel.
//!
//! Account ids and call bindings in these messages are claims, not proof. Verify them against the local call and
//! compare the pairing code over a trusted channel. The sender identity must always come from the transport.

use crate::{CallBinding, GuestMessage};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Message {
    Request {
        account: u64,
    },
    Offer {
        host_account: u64,
        guest_account: u64,
        binding: CallBinding,
        host_nonce: Uuid,
    },
    Answer {
        host_nonce: Uuid,
        guest_nonce: Uuid,
    },
    Confirm {
        host_nonce: Uuid,
        guest_nonce: Uuid,
    },
    Invite {
        host_nonce: Uuid,
        guest_nonce: Uuid,
        invite: Uuid,
    },
    Active {
        host_nonce: Uuid,
        guest_nonce: Uuid,
        invite: Uuid,
    },
    Guest {
        message: GuestMessage,
    },
    End {
        host_nonce: Uuid,
        guest_nonce: Uuid,
    },
}

//! What a waiting job waits for, as ck-motor decides by it: health counts,
//! `ck motor list`, `ck motor first` and the callers' progress. The texts that
//! people see are made next to where the cause is known, and nothing reads a
//! cause back out of them.

use super::restart;
use crate::hosted::{
    outage::{SERVER_UNREACHABLE_LABEL, UNREACHABLE_LABEL, VAULT_LOCKED_LABEL},
    CUT_UPLOAD_LABEL, LEASE_WAIT_LABEL, MACOS_LEASE_WAIT_LABEL, PROJECT_FIRST_LABEL,
    RECONNECTING_LABEL, WINDOWS_LEASE_WAIT_LABEL, WORKSPACE_BUSY_LABEL,
};
use motor_protocol::ProgressWaitingOn;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WaitCause {
    /// Room on a server.
    Capacity,
    /// Free memory on the server that the job already has.
    Memory,
    /// Another build of its project, which `ck motor first` put before it.
    ProjectFirst,
    /// An earlier job on the same checkout.
    Checkout,
    /// An earlier job on a checkout that is a sibling of this one.
    SiblingCheckout,
    /// The checkout's disk on the server, which another job still holds.
    CheckoutDisk,
    /// The connection to its server.
    Reconnecting,
    /// The broker or the account service, which doesn't answer.
    Unreachable,
    /// The server that the job was given, to which no connection gets through.
    ServerUnreachable,
    /// The password of the vault, which nobody has typed since the computer started.
    VaultLocked,
    /// Another server, because its upload was cut before the command started.
    CutUpload,
    /// Another server, because ck-motor restarted.
    Restart,
    /// Something else, or a text of a newer runner.
    Other,
}

impl WaitCause {
    /// The cause behind a text that a runner or a host reported, or ck-motor's
    /// own notice. Only the text travels, so this is where it is read, once.
    pub(crate) fn from_text(text: &str) -> Self {
        match text {
            "permits"
            | "gate job ahead"
            | "cache fill ahead needs more free permits"
            | "older job ahead needs more free permits"
            | "demand exceeds capacity" => return Self::Capacity,
            "memory" => return Self::Memory,
            "workspace owner" => return Self::Checkout,
            "sibling user of this checkout" | "sibling checkout owner" => {
                return Self::SiblingCheckout
            }
            "checkout disk" => return Self::CheckoutDisk,
            _ => {}
        }
        // Figures or advice can follow these.
        [
            ("returned bytes budget", Self::Capacity),
            (LEASE_WAIT_LABEL, Self::Capacity),
            (MACOS_LEASE_WAIT_LABEL, Self::Capacity),
            (WINDOWS_LEASE_WAIT_LABEL, Self::Capacity),
            (PROJECT_FIRST_LABEL, Self::ProjectFirst),
            (WORKSPACE_BUSY_LABEL, Self::Checkout),
            (RECONNECTING_LABEL, Self::Reconnecting),
            (super::RESULT_NOT_FETCHED, Self::Reconnecting),
            (UNREACHABLE_LABEL, Self::Unreachable),
            (SERVER_UNREACHABLE_LABEL, Self::ServerUnreachable),
            (VAULT_LOCKED_LABEL, Self::VaultLocked),
            (CUT_UPLOAD_LABEL, Self::CutUpload),
            (restart::NOTICE, Self::Restart),
        ]
        .into_iter()
        .find(|(start, _)| text.starts_with(start))
        .map_or(Self::Other, |(_, cause)| cause)
    }

    /// Whether the job would start if the servers had more room. Its own
    /// checkout, a setup or a lost connection don't make a platform busy.
    pub(crate) fn is_capacity(self) -> bool {
        matches!(self, Self::Capacity | Self::Memory | Self::ProjectFirst)
    }

    /// Whether an earlier job on the checkout or on a sibling of it is in the way.
    /// Such a wait spends none of the job's queue-wait limit.
    pub(crate) fn is_checkout(self) -> bool {
        matches!(
            self,
            Self::Checkout | Self::SiblingCheckout | Self::CheckoutDisk
        )
    }

    /// Whether this says more to a caller than that the job is placed again
    /// after a restart or a cut upload.
    pub(crate) fn outweighs_notice(self) -> bool {
        matches!(
            self,
            Self::Checkout
                | Self::ProjectFirst
                | Self::Unreachable
                | Self::ServerUnreachable
                | Self::VaultLocked
        )
    }

    /// The reason a caller gets with `queue_wait` progress. A wait that has none
    /// there is reported without one rather than with a guess.
    pub(crate) fn progress(self) -> Option<ProgressWaitingOn> {
        match self {
            Self::Capacity => Some(ProgressWaitingOn::Capacity),
            Self::Memory => Some(ProgressWaitingOn::Memory),
            Self::Checkout => Some(ProgressWaitingOn::Checkout),
            Self::SiblingCheckout => Some(ProgressWaitingOn::SiblingCheckout),
            Self::CheckoutDisk => Some(ProgressWaitingOn::CheckoutDisk),
            Self::ProjectFirst
            | Self::Reconnecting
            | Self::Unreachable
            | Self::ServerUnreachable
            | Self::VaultLocked
            | Self::CutUpload
            | Self::Restart
            | Self::Other => None,
        }
    }
}

/// A wait for a server, as the broker's last answer explains it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LeaseWait {
    pub(crate) cause: WaitCause,
    /// What the job's caller reads after "waiting for".
    pub(crate) text: String,
}

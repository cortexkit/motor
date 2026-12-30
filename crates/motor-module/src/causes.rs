//! Facts for translated messages. Health and diagnostics describe the computer,
//! not the outcome of any particular build, so neither asserts `started`.

use crate::storage::StoreDamage;
use cortexkit_causes::{Cause, CauseDefinition, CauseList, Group, ValueSpec, ValueType};

#[derive(Clone, Copy)]
pub(crate) struct Reason {
    code: &'static str,
    group: &'static str,
    about: &'static str,
}

impl Reason {
    const fn new(code: &'static str, group: &'static str, about: &'static str) -> Self {
        Self { code, group, about }
    }

    pub(crate) fn cause(self) -> Cause {
        Cause::new(self.code, self.group)
    }
}

pub(crate) const ACCOUNT_NOT_ENABLED: Reason = Reason::new(
    "account_not_enabled",
    Group::PERMISSION,
    "The current account does not have access to Remote Builds. Sign in with an account that does.",
);
pub(crate) const ACCOUNT_PERMISSION_MESSAGE: &str = "Remote Builds doesn't have permission to use your CortexKit account. Check the Remote Builds installation.";
pub(crate) const ACCOUNT_PERMISSION_MISSING: Reason = Reason::new(
    "account_permission_missing",
    Group::PERMISSION,
    ACCOUNT_PERMISSION_MESSAGE,
);
pub(crate) const ACCOUNT_UNAVAILABLE: Reason = Reason::new(
    "account_unavailable", Group::CONNECTION,
    "The account service could not provide a sign-in. Check the connection while Remote Builds tries again.",
);
pub(crate) const BUILD_SERVICE_UNAVAILABLE: Reason = Reason::new(
    "build_service_unavailable", Group::CONNECTION,
    "The build service did not answer the account check successfully. Check the connection while Remote Builds tries again.",
);
pub(crate) const CHECKING_SIGN_IN: Reason = Reason::new(
    "checking_sign_in",
    Group::WAIT,
    "The first sign-in check is still in progress. No action is needed.",
);
pub(crate) const CLOCK_BEHIND: Reason = Reason::new(
    "clock_behind",
    Group::SETTINGS,
    "The computer's clock is behind the account service's clock. Correct the date and time.",
);
pub(crate) const JOB_RECORDS_KEPT: Reason = Reason::new(
    "job_records_kept", Group::DISK,
    "Remote Builds started a new history and saved remaining records separately. The folder name is relative to the module's data folder.",
);
pub(crate) const JOB_STORE_MISSING: Reason = Reason::new(
    "job_store_missing", Group::DISK,
    "The main file is missing but build records remain. At startup Remote Builds will save them separately and start a new history.",
);
pub(crate) const JOB_STORE_NEWER: Reason = Reason::new(
    "job_store_newer",
    Group::UPDATE,
    "A newer program wrote the build history. Update Remote Builds to read it.",
);
pub(crate) const JOB_STORE_NOT_CREATED: Reason = Reason::new(
    "job_store_not_created",
    Group::NOT_FOUND,
    "The build history folder does not exist. This is normal before the first start.",
);
pub(crate) const JOB_STORE_UNREADABLE: Reason = Reason::new(
    "job_store_unreadable", Group::DISK,
    "Remote Builds cannot read its build records. Keep the files and review a sanitized diagnostic report before sharing it.",
);

impl StoreDamage {
    pub(crate) fn reason(self) -> Reason {
        match self {
            Self::NewerFormat(_) => JOB_STORE_NEWER,
            Self::CheckpointNotJson | Self::JournalCorrupt => JOB_STORE_UNREADABLE,
        }
    }

    pub(crate) const DAMAGED_CODE: &str = "store_damaged";
    pub(crate) const NEWER_CODE: &str = "store_newer";

    pub(crate) fn is_refusal_code(code: &str) -> bool {
        matches!(code, Self::DAMAGED_CODE | Self::NEWER_CODE)
    }

    pub(crate) fn refusal_code(self) -> &'static str {
        match self {
            Self::NewerFormat(_) => Self::NEWER_CODE,
            Self::CheckpointNotJson | Self::JournalCorrupt => Self::DAMAGED_CODE,
        }
    }

    pub(crate) fn message(self) -> &'static str {
        match self {
            Self::NewerFormat(_) => "A newer version of Remote Builds wrote the build history. Update Remote Builds.",
            Self::CheckpointNotJson | Self::JournalCorrupt => "The build history is damaged, so no build can start. Keep the file and run `ck doctor`.",
        }
    }
}
pub(crate) const LOW_DISK_SPACE: Reason = Reason::new(
    "low_disk_space", Group::DISK,
    "Too little disk space is free for large uploads. Free up space on the volume that holds the build records.",
);
pub(crate) const MODULE_NOT_READY: Reason = Reason::new(
    "module_not_ready",
    Group::WAIT,
    "Remote Builds has not finished starting. If the problem persists, restart the module.",
);
pub(crate) const SIGN_IN_REQUIRED: Reason = Reason::new(
    "sign_in_required",
    Group::SIGN_IN,
    "The account service requires sign-in. Sign in to CortexKit before starting builds.",
);
pub(crate) const SIGN_IN_UNCONFIRMED: Reason = Reason::new(
    "sign_in_unconfirmed",
    Group::SIGN_IN,
    "The sign-in check failed or is out of date. Check the connection and the CortexKit sign-in.",
);
pub(crate) const UPDATE_REQUIRED: Reason = Reason::new(
    "update_required",
    Group::UPDATE,
    "The build service requires a newer client. Update Remote Builds.",
);
pub(crate) const VAULT_LOCKED: Reason = Reason::new(
    "vault_locked",
    Group::VAULT_LOCKED,
    "The vault cannot open the account key. Check its status; a password may not be the remedy.",
);

/// The release file and `ck-motor --causes` identify the installed module, even
/// when the executable is run outside the service without a module id.
pub fn list() -> CauseList {
    let mut list = CauseList::new("motor");
    for reason in [
        ACCOUNT_NOT_ENABLED,
        ACCOUNT_PERMISSION_MISSING,
        ACCOUNT_UNAVAILABLE,
        BUILD_SERVICE_UNAVAILABLE,
        CHECKING_SIGN_IN,
        CLOCK_BEHIND,
        JOB_RECORDS_KEPT,
        JOB_STORE_MISSING,
        JOB_STORE_NEWER,
        JOB_STORE_NOT_CREATED,
        JOB_STORE_UNREADABLE,
        LOW_DISK_SPACE,
        MODULE_NOT_READY,
        SIGN_IN_REQUIRED,
        SIGN_IN_UNCONFIRMED,
        UPDATE_REQUIRED,
        VAULT_LOCKED,
    ] {
        let mut entry = CauseDefinition::new(reason.code, reason.group, reason.about);
        if reason.code == JOB_RECORDS_KEPT.code {
            entry = entry.with_value(ValueSpec::new("folder", ValueType::Name).optional());
        } else if reason.code == LOW_DISK_SPACE.code {
            entry = entry
                .with_value(ValueSpec::new("free", ValueType::Size))
                .with_value(ValueSpec::new("minimum", ValueType::Size));
        }
        list = list.with_cause(entry);
    }
    list
}

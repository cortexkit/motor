//! Shared exec-remote/v1 contract. Caller types are re-exported from
//! `cortexkit-exec-remote-types`; runner frames are JSON objects preceded by a four-byte
//! big-endian byte length; output and bundle payloads use standard padded base64.
//! File chunks can travel as payload records with raw bytes instead, once a peer
//! has asked for them in its Hello.
//! Unknown object fields are deliberately ignored for additive compatibility.

mod codec;
mod environment;
pub mod job_runner_profile;
pub mod logging;
pub mod macos_vm;
pub mod output_rewrite;
pub mod runner_diagnostics;
mod tenant;
mod types;

pub use codec::{
    decode_frame, decode_payload_record, encode_payload_record, read_frame, read_frame_async,
    read_record, read_record_async, write_frame, write_frame_async,
    write_terminal_with_memory_async, DecodedFrame, TerminalMemory, MAX_FRAME_BYTES,
};
pub use environment::allowed_env;
pub use tenant::*;
pub use types::*;

pub const PROTOCOL_VERSION: u32 = 1;
pub const CAPABILITY: &str = "exec-remote/v1";

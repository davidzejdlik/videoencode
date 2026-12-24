pub mod dispatch;
pub mod error;
pub mod models;
pub mod presets;
pub mod progress;
pub mod protocol;
pub mod raw_codec;
pub mod rs_codec;
pub mod stego_audio;
pub mod stego_chroma;
pub(crate) mod stego_common;
pub mod stego_dsss;
pub mod stego_dwt_svd;
pub mod stego_envelope;
pub mod stego_iss;
pub mod stego_jnd;
pub mod stego_jnd_wp;
pub mod stego_neural;
pub mod stego_qim;
pub mod stego_sei;
pub mod stego_stdm;
pub mod stego_temporal;
pub mod tools;
pub mod updater;
pub mod youtube_codec;
pub mod youtube_dl;

pub use dispatch::{
    capacity, decode, decode_with_hint, default_encode_output_path, encode, inspect,
    inspect_with_hint, keygen, DecodeRequest, EncodeRequest, KeygenResult,
};
pub use error::{CoreError, Result};
pub use presets::{
    build_config, calculate_capacity, preset_config, CapacityResult, ConfigOverrides, EncodeConfig,
    PRESET_NAMES,
};
pub use progress::{CancelToken, ProgressCb, ProgressEvent};
pub use protocol::PayloadHeader;
pub use raw_codec::{DecodeResult, EncodeResult, HeaderInfo, InspectResult, StreamInfo};
pub use tools::{probe_tools, require_tool, ToolStatus, ToolsReport};

#[cfg(test)]
mod tests;

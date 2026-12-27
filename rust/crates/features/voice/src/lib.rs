//! Voice input: the live preview relay, the online upload transcription and the turn contribution.

mod api;
mod audio;
mod config;
mod decode;
mod device_fields;
mod edit_list;
mod entry;
mod failure_text;
mod file;
mod matroska;
mod openai_realtime;
mod opus;
mod recording;
mod recordings;
mod recordings_cache;
mod recordings_warmup;
mod relay;
mod resample;
mod talk;
mod transcription;
mod transcription_session;
mod turn;
mod upload_limit;
mod wav;

pub use api::UPLOAD_PATH;
pub use device_fields::DEVICE_CAPTURE_SETTINGS_FIELD;
pub use entry::register;
pub use file::transcribe_file;

//! Header metadata of a progressive source.
//!
//! A source exposes these fields before its bytes are served, so the server can
//! create the `PROCESSING` asset and send the first `play` frame without waiting
//! for the download to finish.

use lc_domain::VideoCrop;

/// Header of a progressive MP4 stream.
#[derive(Debug, Clone, Default)]
pub struct ProgressiveHead {
    /// Raw `content-type` header of the source.
    pub content_type: String,
    /// Size announced by the server, in bytes.
    pub total_bytes: Option<u64>,
    /// Media duration in centiseconds, when the index declares it.
    pub duration_cs: Option<i64>,
    /// Width of the first video track, in pixels.
    pub width: Option<i64>,
    /// Height of the first video track, in pixels.
    pub height: Option<i64>,
    /// Black borders read on the first seconds of the source, when known by
    /// the first fragment (see [`crate::crop`]).
    pub crop: Option<VideoCrop>,
}

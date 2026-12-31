//! Kotodama wire protocol.
//!
//! * [`media`]   – binary video/audio packets (the hot path)
//! * [`control`] – JSON control messages for the client and model links
//! * [`action`]  – desktop actions a model can emit
//! * [`geometry`] – screen <-> stream coordinate mapping

pub mod action;
pub mod collaboration;
pub use collaboration::{ActionSpeed, Annotation, AnnotationKind, ModelSpeed};
pub mod app;
pub mod captions;
pub mod config_file;
pub mod control;
pub mod geometry;
pub mod media;
pub mod record;

pub use action::{Action, DocumentOp, MacApp, MouseButton, Point, ScrollDirection};
pub use control::*;
pub use geometry::{fit_stream_size, Rect, Size, StreamGeometry};
pub use media::{AudioChunk, MediaKind, MediaPacket, VideoFrame};

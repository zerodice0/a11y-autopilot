use std::path::Path;
use std::time::Duration;

use super::{invalid, Args, Content, Target, ToolOutput, ToolResult};
use crate::backend::Backend;
use crate::cancel::CancelToken;
use crate::engine::record::{FrameOptions, Selection};
use crate::engine::{Engine, DEFAULT_IMAGE_SIZE};

pub(super) fn call<B: Backend>(
    engine: &Engine<B>,
    args: &Args<'_>,
    cancel: &CancelToken,
) -> ToolResult {
    match args.nonempty("kind")? {
        Some("frames") => {
            args.only(&[
                "kind",
                "window",
                "app",
                "display",
                "count",
                "fps",
                "maxWidth",
                "maxHeight",
                "durationMs",
                "saveTo",
            ])?;
            let selection = match Target::parse(args, true)? {
                Target::Window(id) => Selection::Window(id),
                Target::App(name) => Selection::App(name),
                Target::Display(id) => Selection::Display(id),
            };
            let options = FrameOptions {
                count: args
                    .uint("count", 1, 120)?
                    .ok_or_else(|| invalid("count is required"))? as u32,
                fps: args.uint("fps", 1, 15)?.unwrap_or(5) as u32,
                max_size: (
                    args.uint("maxWidth", 1, 3840)?
                        .unwrap_or(u64::from(DEFAULT_IMAGE_SIZE.0)) as u32,
                    args.uint("maxHeight", 1, 2400)?
                        .unwrap_or(u64::from(DEFAULT_IMAGE_SIZE.1)) as u32,
                ),
                duration: args
                    .uint("durationMs", 1, 120_000)?
                    .map(Duration::from_millis),
                directory: args.nonempty("saveTo")?.map(absolute).transpose()?,
            };
            let (value, png) = engine.record_frames(selection, &options, cancel)?;
            let mut result = ToolOutput::json(value, false);
            if let Some(data) = png {
                result.content.push(Content::Image {
                    data,
                    mime: "image/png",
                });
            }
            Ok(result)
        }
        Some("audio") => {
            args.only(&["kind", "durationMs", "saveTo"])?;
            let ms = args
                .uint("durationMs", 1, 300_000)?
                .ok_or_else(|| invalid("durationMs is required"))?;
            let path = absolute(
                args.nonempty("saveTo")?
                    .ok_or_else(|| invalid("saveTo is required"))?,
            )?;
            if !path
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("wav"))
            {
                return Err(invalid("saveTo must name a new .wav file"));
            }
            engine
                .record_system_audio(ms as u32, path, cancel)
                .map(|value| ToolOutput::json(value, false))
        }
        _ => Err(invalid("kind must be frames or audio")),
    }
}

pub(super) fn absolute(path: &str) -> Result<&Path, crate::engine::ToolError> {
    let path = Path::new(path);
    if !path.is_absolute() {
        return Err(invalid("saveTo must be an absolute path"));
    }
    Ok(path)
}

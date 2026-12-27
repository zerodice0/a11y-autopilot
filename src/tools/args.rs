//! Argument validation shared by the desktop tools.

use std::path::Path;

use serde_json::{Map, Value};

use crate::engine::capture::{FramePoint, FrameRegion};
use crate::engine::frames::parse_frame;
use crate::engine::record::require_new;
use crate::engine::ToolError;

pub(crate) fn invalid(message: impl Into<String>) -> ToolError {
    ToolError::new("invalid_arguments", message)
}

pub(super) fn absolute(path: &str) -> Result<&Path, ToolError> {
    let path = Path::new(path);
    if !path.is_absolute() {
        return Err(invalid("saveTo must be an absolute path"));
    }
    Ok(path)
}

pub(crate) struct Args<'a> {
    values: &'a Map<String, Value>,
    prefix: &'a str,
}

impl<'a> Args<'a> {
    pub(crate) fn parse(value: &'a Value, prefix: &'a str) -> Result<Self, ToolError> {
        let values = value
            .as_object()
            .ok_or_else(|| invalid(format!("{prefix}: expected an object")))?;
        Ok(Self { values, prefix })
    }

    pub(crate) fn only(&self, fields: &[&str]) -> Result<(), ToolError> {
        if let Some(key) = self.values.keys().find(|k| !fields.contains(&k.as_str())) {
            return Err(self.error(key, "unknown argument"));
        }
        Ok(())
    }

    fn error(&self, key: &str, message: &str) -> ToolError {
        if self.prefix == "arguments" {
            invalid(format!("{key}: {message}"))
        } else {
            invalid(format!("{}.{key}: {message}", self.prefix))
        }
    }

    pub(crate) fn get(&self, key: &str) -> Option<&'a Value> {
        self.values.get(key).filter(|v| !v.is_null())
    }

    pub(crate) fn within_json_bytes(&self, limit: usize) -> bool {
        struct Budget(usize);
        impl std::io::Write for Budget {
            fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
                self.0 = self.0.checked_sub(data.len()).ok_or(std::io::ErrorKind::InvalidData)?;
                Ok(data.len())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        serde_json::to_writer(Budget(limit), self.values).is_ok()
    }

    pub(crate) fn text(&self, key: &str) -> Result<Option<&'a str>, ToolError> {
        self.get(key)
            .map(|v| {
                v.as_str()
                    .ok_or_else(|| self.error(key, "expected a string"))
            })
            .transpose()
    }

    pub(crate) fn nonempty(&self, key: &str) -> Result<Option<&'a str>, ToolError> {
        self.text(key)?
            .map(|s| {
                if s.trim().is_empty() {
                    Err(self.error(key, "must not be empty"))
                } else {
                    Ok(s)
                }
            })
            .transpose()
    }

    /// `saveTo` of a tool that writes one picture: a new .png file.
    pub(crate) fn new_png(&self) -> Result<Option<&'a Path>, ToolError> {
        let Some(path) = self.nonempty("saveTo")?.map(absolute).transpose()? else {
            return Ok(None);
        };
        if path.extension().and_then(|e| e.to_str()) != Some("png") {
            return Err(invalid("saveTo must name a new .png file"));
        }
        require_new(path)?;
        Ok(Some(path))
    }

    pub(crate) fn boolean(&self, key: &str) -> Result<Option<bool>, ToolError> {
        self.get(key)
            .map(|v| {
                v.as_bool()
                    .ok_or_else(|| self.error(key, "expected a boolean"))
            })
            .transpose()
    }

    pub(crate) fn uint(&self, key: &str, min: u64, max: u64) -> Result<Option<u64>, ToolError> {
        self.get(key)
            .map(|v| {
                v.as_u64()
                    .or_else(|| {
                        v.as_f64()
                            .filter(|n| *n >= 0.0 && *n < u64::MAX as f64 && n.fract() == 0.0)
                            .map(|n| n as u64)
                    })
                    .filter(|n| (min..=max).contains(n))
                    .ok_or_else(|| {
                        self.error(key, &format!("expected an integer from {min} to {max}"))
                    })
            })
            .transpose()
    }

    pub(crate) fn number(&self, key: &str) -> Result<f64, ToolError> {
        self.get(key)
            .and_then(Value::as_f64)
            .filter(|n| n.is_finite())
            .ok_or_else(|| self.error(key, "required finite number"))
    }

    pub(crate) fn menu_path(&self) -> Result<Vec<String>, ToolError> {
        let Some(path) = self.get("path") else {
            return Ok(Vec::new());
        };
        let path = path
            .as_array()
            .ok_or_else(|| self.error("path", "expected an array of menu labels"))?;
        if path.is_empty() {
            return Err(self.error(
                "path",
                "give at least one label, or omit path for the top level",
            ));
        }
        path.iter()
            .enumerate()
            .map(|(i, label)| {
                label
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
                    .map(str::to_owned)
                    .ok_or_else(|| self.error(&format!("path[{i}]"), "expected a nonempty label"))
            })
            .collect()
    }

    fn frame_point(&self) -> Result<FramePoint, ToolError> {
        let frame = self
            .nonempty("frame")?
            .map(|s| {
                parse_frame(s).ok_or_else(|| {
                    self.error(
                        "frame",
                        "expected a frame id for this desktop from desktop_screenshot",
                    )
                })
            })
            .transpose()?;
        Ok(FramePoint {
            x: self.number("x")?,
            y: self.number("y")?,
            frame,
        })
    }

    pub(crate) fn point(value: &'a Value) -> Result<FramePoint, ToolError> {
        let args = Args::parse(value, "at")?;
        args.only(&["x", "y", "frame"])?;
        args.frame_point()
    }

    pub(crate) fn region(value: &'a Value) -> Result<FrameRegion, ToolError> {
        let args = Args::parse(value, "region")?;
        args.only(&["x", "y", "width", "height", "frame"])?;
        let width = args.number("width")?;
        let height = args.number("height")?;
        if width <= 0.0 || height <= 0.0 {
            return Err(invalid("region: width and height must be positive"));
        }
        Ok(FrameRegion {
            origin: args.frame_point()?,
            width,
            height,
        })
    }
}

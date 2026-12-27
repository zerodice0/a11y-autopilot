//! `browser_screenshot`: a picture of one tab.

use std::path::Path;

use serde_json::{json, Value};

use super::*;
use crate::browser::plan::{parse_target, Target};
use crate::engine::record::save_png;
use crate::engine::DEFAULT_IMAGE_SIZE;
use crate::image::Pixels;
use crate::tools::args::{invalid, Args};
use crate::tools::base64_decode;

/// Height a whole page is shrunk to when the caller does not say.
pub(super) const FULL_PAGE_HEIGHT: u32 = 2000;
pub(super) const MAX_WIDTH: u32 = 3840;
pub(super) const MAX_HEIGHT: u32 = 16_384;

struct Request<'a> {
    tab: TabRef,
    target: Option<Target>,
    full_page: bool,
    max_size: (u32, u32),
    save: Option<&'a Path>,
    image: bool,
}

fn parse(args: &Value) -> Result<Request<'_>, ToolError> {
    let fields = Args::parse(args, "arguments")?;
    fields.only(&["tab", "target", "fullPage", "maxWidth", "maxHeight", "saveTo", "image"])?;
    let tab = parse_tab(args).map_err(invalid)?;
    let target = match fields.get("target") {
        None => None,
        Some(_) => parse_target(args.as_object().expect("parsed arguments"), "arguments").map_err(invalid)?,
    };
    let full_page = fields.boolean("fullPage")?.unwrap_or(false);
    if full_page && target.is_some() {
        return Err(invalid("give target or fullPage, not both"));
    }
    let save = fields.new_png()?;
    let image = fields.boolean("image")?.unwrap_or(true);
    if !image && save.is_none() {
        return Err(invalid("image: false needs saveTo"));
    }
    let size = |key: &str, max: u32, default: u32| {
        fields.uint(key, 1, u64::from(max)).map(|n| n.map_or(default, |n| n as u32))
    };
    let height = if full_page { FULL_PAGE_HEIGHT } else { DEFAULT_IMAGE_SIZE.1 };
    Ok(Request {
        tab,
        target,
        full_page,
        max_size: (size("maxWidth", MAX_WIDTH, DEFAULT_IMAGE_SIZE.0)?, size("maxHeight", MAX_HEIGHT, height)?),
        save,
        image,
    })
}

/// Width and height of a PNG, from its header.
fn png_size(png: &[u8]) -> Option<(u32, u32)> {
    let number = |at: usize| Some(u32::from_be_bytes(png.get(at..at + 4)?.try_into().ok()?));
    png.starts_with(b"\x89PNG").then_some((number(16)?, number(20)?))
}

/// The part of what Chrome drew that was asked for, no larger than `max`.
fn finish(png: Vec<u8>, crop: Option<&Value>, ratio: f64, max: (u32, u32)) -> Result<(Vec<u8>, u32, u32), String> {
    let (width, height) = png_size(&png).ok_or("not a PNG")?;
    if crop.is_none() && width <= max.0 && height <= max.1 {
        return Ok((png, width, height));
    }
    let mut pixels = Pixels::from_png(&png)?;
    if let Some(crop) = crop {
        let edge = |key: &str| crop[key].as_f64().unwrap_or(0.0) * ratio;
        let (x, y) = (edge("x"), edge("y"));
        let (left, top) = (x.floor() as i64, y.floor() as i64);
        let (right, bottom) = ((x + edge("width")).ceil() as i64, (y + edge("height")).ceil() as i64);
        pixels = pixels.crop(left, top, right - left, bottom - top).ok_or("the element is not in the picture")?;
    }
    let pixels = pixels.fit(max.0, max.1);
    Ok((pixels.to_png()?, pixels.width, pixels.height))
}

impl Browser {
    pub(super) fn screenshot(&self, args: &Value, cancel: &CancelToken) -> Result<ToolOutput, ToolError> {
        let request = parse(args)?;
        let mut conn = self.client.connect(cancel).map_err(tool_error)?;
        let tabs = list_tabs(&mut conn)?;
        let tab = operable_tab(&tabs, &request.tab)?;
        open_tab(&mut conn, tab, self.lock_wait, None)?;
        let mut params = match &request.target {
            Some(target) => run::find_target(&mut conn, &self.refs, tab.tab, target, cancel, &self.cfg)?,
            None => json!({}),
        };
        params["tab"] = json!(tab.tab);
        params["fullPage"] = json!(request.full_page);
        params["maxWidth"] = json!(request.max_size.0);
        params["maxHeight"] = json!(request.max_size.1);
        let shot = conn.call("screenshot", params, self.cfg.call_timeout).map_err(tool_error)?;
        // The page may have changed under the picture: neither its address before nor after may be off limits.
        let urls = shot["urls"].as_array().map(Vec::as_slice).unwrap_or_default();
        for url in urls {
            policy::check_page(url.as_str().unwrap_or_default()).map_err(|m| ToolError::new("forbidden_tab", m))?;
        }
        let bad = |what: String| ToolError::new("relay_error", format!("unreadable picture: {what}"));
        let length = shot["length"].as_u64().unwrap_or(0) as usize;
        let mut text = shot["data"].as_str().unwrap_or_default().to_string();
        while text.len() < length {
            let part = conn
                .call("screenshotPart", json!({ "tab": tab.tab, "from": text.len() }), SHORT_CALL)
                .map_err(tool_error)?;
            match part["data"].as_str() {
                Some(more) if !more.is_empty() => text.push_str(more),
                _ => return Err(bad("a part of it is missing".into())),
            }
        }
        // The debugger goes off the tab as soon as the picture is here.
        drop(conn);

        let png = base64_decode(&text).ok_or_else(|| bad("not Base64".into()))?;
        let ratio = shot["pixelRatio"].as_f64().unwrap_or(1.0);
        let crop = shot.get("crop").filter(|c| !c.is_null());
        let (png, width, height) = finish(png, crop, ratio, request.max_size).map_err(bad)?;
        if let Some(path) = request.save {
            save_png(path, &png, cancel)?;
        }
        let url = urls.last().and_then(Value::as_str).unwrap_or(&tab.url);
        let (shown_width, shown_height) = (shot["width"].as_f64().unwrap_or(0.0), shot["height"].as_f64().unwrap_or(0.0));
        let summary = json!({
            "tab": tab.tab, "url": url, "width": width, "height": height,
            "shows": { "width": shown_width.round(), "height": shown_height.round() },
            "path": request.save,
        });
        if !request.image {
            return Ok(json_output(summary, false));
        }
        let mut line = format!("tab {} · url {url} · {width}x{height} px", tab.tab);
        if f64::from(width) < shown_width * 0.95 {
            line.push_str(&format!(" · shrunk from {shown_width:.0}x{shown_height:.0}; use target for a part of the page, or a larger maxWidth and maxHeight"));
        }
        if let Some(path) = request.save {
            line.push_str(&format!(" · saved to {}", path.display()));
        }
        Ok(ToolOutput {
            content: vec![Content::Image { data: png, mime: "image/png" }, Content::Text(line)],
            structured: request.save.map(|_| summary),
            is_error: false,
        })
    }
}

//! Bow's tools, offered to George (and its image helper agent) through
//! `GET /api/tools` and `POST /api/tools/call`. Only image work lives here:
//! files, shell, web search and browser control are George's own, better tools.
//! Image search/download and page grabs run over the WebSocket instead, for
//! their progress events.

pub mod controlled_browser;
pub mod image_curate;
pub mod image_search;

use anyhow::Result;
use serde_json::{json, Value};

fn check_file_path_guardrails(path: &str) -> Result<()> {
    let lower = path.to_lowercase().replace('\\', "/");
    // Never write into system locations.
    let blocked: &[&str] = &[
        "c:/windows/", "c:/program files/", "/etc/", "/usr/", "/bin/",
        "c:/system32", "c:/users/all users/",
    ];
    for b in blocked {
        if lower.starts_with(b) {
            return Err(anyhow::anyhow!(
                "Guardrail blocked: path '{}' is in a protected system directory", path
            ));
        }
    }
    Ok(())
}

pub fn tool_schemas() -> Vec<Value> {
    vec![
        json!({
            "name": "image_verify",
            "description": "Analyze a local image with vision AI. Identify people, describe contents.",
            "input_schema": {
                "type": "object",
                "properties": {
                    "image_path": { "type": "string" },
                    "prompt": { "type": "string" }
                },
                "required": ["image_path", "prompt"]
            }
        }),
        json!({
            "name": "image_dedupe",
            "description": "Find perceptual near-duplicate images in a folder (pHash) and optionally quarantine the redundant copies, keeping the highest-resolution image of each group. Use to clean an image set before training. Non-destructive: with apply=true, duplicates are MOVED into a '_bow_dupes' subfolder, not deleted.",
            "input_schema": {
                "type": "object",
                "properties": {
                    "dir": { "type": "string", "description": "Absolute path to the folder of images." },
                    "threshold": { "type": "integer", "description": "Max Hamming distance (0=identical) for two images to count as duplicates. Default 10. Lower = stricter." },
                    "recursive": { "type": "boolean", "description": "Recurse into subfolders. Default false." },
                    "apply": { "type": "boolean", "description": "false (default) = report only; true = move duplicates into _bow_dupes." }
                },
                "required": ["dir"]
            }
        }),
        json!({
            "name": "image_stats",
            "description": "Read-only report on an image folder: file count, format breakdown, resolution range, corrupt files, and total size. Use to inspect a set before/after curation.",
            "input_schema": {
                "type": "object",
                "properties": {
                    "dir": { "type": "string", "description": "Absolute path to the folder of images." },
                    "recursive": { "type": "boolean", "description": "Recurse into subfolders. Default false." }
                },
                "required": ["dir"]
            }
        }),
        json!({
            "name": "image_resize",
            "description": "Resize and/or convert every image from src_dir into dest_dir for a training set. Non-destructive (originals untouched). Only downscales — images already within max_dim keep their size.",
            "input_schema": {
                "type": "object",
                "properties": {
                    "src_dir": { "type": "string", "description": "Source folder of images." },
                    "dest_dir": { "type": "string", "description": "Output folder (created if missing)." },
                    "max_dim": { "type": "integer", "description": "Cap the longest side to this many pixels. Default 1024." },
                    "format": { "type": "string", "description": "Output format: 'jpeg', 'png', or 'webp'. Default 'png'." },
                    "recursive": { "type": "boolean", "description": "Recurse into subfolders. Default false." }
                },
                "required": ["src_dir", "dest_dir"]
            }
        }),
        json!({
            "name": "image_autotag",
            "description": "Caption every image in a folder for LoRA/Stable Diffusion training using the loaded local vision model, writing a '<name>.txt' sidecar next to each image (kohya caption convention). Requires a vision-capable model loaded in the local engine. Skips images that already have a .txt unless overwrite is set.",
            "input_schema": {
                "type": "object",
                "properties": {
                    "dir": { "type": "string", "description": "Folder of images to tag." },
                    "style": { "type": "string", "description": "'tags' (comma-separated booru-style tags, default) or 'caption' (one natural-language sentence)." },
                    "trigger": { "type": "string", "description": "Optional trigger/activation word prepended to every caption (e.g. the character or person's name)." },
                    "recursive": { "type": "boolean", "description": "Recurse into subfolders. Default false." },
                    "overwrite": { "type": "boolean", "description": "Re-tag images that already have a .txt sidecar. Default false." }
                },
                "required": ["dir"]
            }
        }),
    ]
}

/// What a tool call needs from the running app.
pub struct ToolCtx<'a> {
    /// The shared engine's OpenAI-style address and the model it has loaded.
    pub llm_base_url: &'a str,
    pub llm_model: &'a str,
}

pub async fn dispatch(tool_name: &str, input: &Value, ctx: &ToolCtx<'_>) -> Result<Value> {
    let &ToolCtx { llm_base_url, llm_model } = ctx;
    match tool_name {
        "image_verify" => {
            let image_path = input["image_path"]
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("image_verify: missing 'image_path'"))?;
            let prompt = input["prompt"]
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("image_verify: missing 'prompt'"))?;
            let s = image_search::image_verify(image_path, prompt, llm_base_url, llm_model).await?;
            Ok(json!(s))
        }
        "image_dedupe" => {
            let dir = input["dir"]
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("image_dedupe: missing 'dir'"))?;
            let threshold = input["threshold"].as_u64().unwrap_or(10) as u32;
            let recursive = input["recursive"].as_bool().unwrap_or(false);
            let apply = input["apply"].as_bool().unwrap_or(false);
            let s = image_curate::image_dedupe(dir, threshold, recursive, apply).await?;
            Ok(json!(s))
        }
        "image_stats" => {
            let dir = input["dir"]
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("image_stats: missing 'dir'"))?;
            let recursive = input["recursive"].as_bool().unwrap_or(false);
            let s = image_curate::image_stats(dir, recursive).await?;
            Ok(json!(s))
        }
        "image_resize" => {
            let src_dir = input["src_dir"]
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("image_resize: missing 'src_dir'"))?;
            let dest_dir = input["dest_dir"]
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("image_resize: missing 'dest_dir'"))?;
            let max_dim = input["max_dim"].as_u64().unwrap_or(1024) as u32;
            let format = input["format"].as_str().unwrap_or("png");
            let recursive = input["recursive"].as_bool().unwrap_or(false);
            check_file_path_guardrails(dest_dir)?;
            let s = image_curate::image_resize(src_dir, dest_dir, max_dim, format, recursive).await?;
            Ok(json!(s))
        }
        "image_autotag" => {
            let dir = input["dir"]
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("image_autotag: missing 'dir'"))?;
            let style = input["style"].as_str().unwrap_or("tags");
            let trigger = input["trigger"].as_str().unwrap_or("");
            let recursive = input["recursive"].as_bool().unwrap_or(false);
            let overwrite = input["overwrite"].as_bool().unwrap_or(false);
            let s = image_search::image_autotag(
                dir, style, trigger, recursive, overwrite, llm_base_url, llm_model,
            ).await?;
            Ok(json!(s))
        }
        other => Err(anyhow::anyhow!("unknown tool '{}'", other)),
    }
}

/// True for tools that ask the vision model (they need a loaded model).
pub fn needs_model(tool_name: &str) -> bool {
    matches!(tool_name, "image_verify" | "image_autotag")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_image_tools_are_offered() {
        let names: Vec<String> = tool_schemas().iter()
            .map(|t| t["name"].as_str().unwrap().to_string()).collect();
        assert_eq!(names, ["image_verify", "image_dedupe", "image_stats", "image_resize", "image_autotag"]);
    }

    #[test]
    fn writing_into_system_folders_is_refused() {
        assert!(check_file_path_guardrails(r"C:\Windows\System32\x").is_err());
        assert!(check_file_path_guardrails(r"E:\BRADYS\out").is_ok());
    }

    #[tokio::test]
    async fn unknown_tools_are_refused() {
        let ctx = ToolCtx { llm_base_url: "", llm_model: "" };
        assert!(dispatch("shell_exec", &json!({}), &ctx).await.is_err());
    }
}

#![allow(clippy::disallowed_methods)]
// reason: preview functions run on blocking workers and must touch files.

use std::path::Path;

use crate::ext::registry::CommandRef;
use fldr_model::preview_cache::{PreviewResult, SlidePreview};

#[derive(serde::Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
enum ExtPreview {
    Table {
        headers: Vec<String>,
        rows: Vec<Vec<String>>,
        #[serde(default)]
        truncated: bool,
    },
    Document {
        #[serde(default)]
        title: String,
        blocks: Vec<String>,
        #[serde(default)]
        truncated: bool,
    },
    Presentation {
        slides: Vec<ExtSlide>,
        #[serde(default)]
        truncated: bool,
    },
    Error {
        message: String,
    },
}

#[derive(serde::Deserialize)]
struct ExtSlide {
    #[serde(default)]
    title: String,
    #[serde(default)]
    body: Vec<String>,
}

pub(crate) fn run_declarative_preview(cmd: &CommandRef, input: &Path) -> PreviewResult {
    use fldr_model::ext_model::PreviewOutput;
    if !crate::fs::preview::helper_input(input) {
        return PreviewResult::Error("Preview extension unavailable for this location".into());
    }
    let ext = match cmd.command.output {
        PreviewOutput::Image => "png",
        _ => "json",
    };
    let output =
        std::env::temp_dir().join(format!("fldr-preview-{}.{}", uuid::Uuid::new_v4(), ext));
    let argv = super::argv::build_thumb_argv(&cmd.command.run, input, &output);
    let Some((program, args)) = argv.split_first() else {
        return PreviewResult::Error("Preview extension has no command".into());
    };
    let Some(program) = super::approved_program(&cmd.tools, program) else {
        return PreviewResult::Error(format!("preview uses undeclared tool: {program}"));
    };
    let mut cmd_proc = std::process::Command::new(program);
    cmd_proc.args(args);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd_proc.creation_flags(0x0800_0000);
    }
    let ran = crate::fs::preview::run_file_helper(&mut cmd_proc);
    let result = match ran {
        Ok(out) if out.success() => match cmd.command.output {
            PreviewOutput::Image => super::img::image_file_to_preview(&output),
            _ => read_preview_json(&output)
                .map_err(|e| e.to_string())
                .and_then(|json| ext_preview_from_json(&json))
                .unwrap_or_else(PreviewResult::Error),
        },
        Ok(out) => PreviewResult::Error(format!("Preview extension failed ({out})")),
        Err(e) => PreviewResult::Error(e.to_string()),
    };
    let _ = std::fs::remove_file(output);
    result
}

fn read_preview_json(path: &Path) -> std::io::Result<String> {
    use std::io::Read;
    const LIMIT: u64 = 2 * 1024 * 1024;
    let meta = std::fs::symlink_metadata(path)?;
    if !meta.is_file() || meta.len() > LIMIT || crate::fs::preview::is_cloud_placeholder(path) {
        return Err(std::io::Error::other("Invalid or oversized preview output"));
    }
    let mut text = String::new();
    std::fs::File::open(path)?.take(LIMIT + 1).read_to_string(&mut text)?;
    if text.len() as u64 > LIMIT {
        return Err(std::io::Error::other("Preview exceeds 2 MiB"));
    }
    Ok(text)
}

pub(crate) fn ext_preview_from_json(json: &str) -> Result<PreviewResult, String> {
    match serde_json::from_str::<ExtPreview>(json).map_err(|e| e.to_string())? {
        ExtPreview::Table {
            headers,
            rows,
            truncated,
        } => Ok(PreviewResult::Table {
            headers,
            rows,
            truncated,
        }),
        ExtPreview::Document {
            title,
            blocks,
            truncated,
        } => Ok(PreviewResult::Document {
            title,
            blocks,
            truncated,
        }),
        ExtPreview::Presentation { slides, truncated } => Ok(PreviewResult::Presentation {
            slides: slides
                .into_iter()
                .map(|s| SlidePreview {
                    title: s.title,
                    body: s.body,
                })
                .collect(),
            truncated,
        }),
        ExtPreview::Error { message } => Ok(PreviewResult::Error(message)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn helper_json_requires_a_bounded_regular_file() {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), b"{}").unwrap();
        assert_eq!(read_preview_json(file.path()).unwrap(), "{}");
        file.as_file().set_len(2 * 1024 * 1024 + 1).unwrap();
        assert!(read_preview_json(file.path()).is_err());
        assert!(read_preview_json(file.path().parent().unwrap()).is_err());
    }

    #[test]
    fn invalid_preview_json_becomes_error() {
        assert!(ext_preview_from_json("{ nope").is_err());
    }
}

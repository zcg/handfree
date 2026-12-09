//! What the current model accepts as input, for the prompt and for the attachment gates.
//!
//! What the provider and the catalog say is the source of truth: an explicit `model_options[model]` /
//! `model_capabilities` override, then the `input_modalities` the provider's model list and the catalog wrote into
//! models.json, then the bundled model-metadata.json, and only then a small built-in table of well-known families as
//! a last resort. Nothing here makes a network call: the picker and the catalog sync fill models.json, and a model
//! released after this build is understood once its provider lists it. Unknown is not the same as "no": an
//! unadvertised model is allowed to try, and the existing image-strip path handles an API that rejects the part.

use crate::config::Config;
use crate::modelmetadata;
use crate::providers::ProviderKind;
use crate::settings;
use serde_json::{Map, Value, json};

pub const IMAGE_FORMATS: [&str; 4] = ["png", "jpeg", "gif", "webp"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Support {
    Yes,
    No,
    /// The provider/model did not say. Send it and let the API decide.
    Unknown,
}

impl Support {
    pub fn label(self) -> &'static str {
        match self {
            Support::Yes => "yes",
            Support::No => "no",
            Support::Unknown => "unknown",
        }
    }

    /// Unknown is allowed: the API may accept it, and a rejection is handled by stripping the images.
    pub fn accepts(self) -> bool {
        !matches!(self, Support::No)
    }

    fn parse(value: &Value) -> Option<Support> {
        match value {
            Value::Bool(true) => Some(Support::Yes),
            Value::Bool(false) => Some(Support::No),
            Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
                "yes" | "true" | "supported" | "on" | "1" => Some(Support::Yes),
                "no" | "false" | "unsupported" | "off" | "0" => Some(Support::No),
                "unknown" | "auto" => Some(Support::Unknown),
                _ => None,
            },
            _ => None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct ModelCapabilities {
    pub model: String,
    pub provider: ProviderKind,
    pub images: Support,
    pub video: Support,
    pub audio: Support,
    pub image_formats: &'static [&'static str],
    pub max_image_bytes: usize,
    pub max_images: usize,
    pub source: &'static str,
}

impl ModelCapabilities {
    pub fn accepts_images(&self) -> bool {
        self.images.accepts()
    }

    /// A short line for a switch note, a picker or a log.
    pub fn summary(&self) -> String {
        format!(
            "images: {} ({}; up to {} per message, {} bytes each); video: {}",
            self.images.label(),
            self.image_formats.join("/"),
            self.max_images,
            self.max_image_bytes,
            self.video.label()
        )
    }

    /// The part to put in the user message: a native image when the model takes one, otherwise a text note
    /// naming the saved file. The file is stored either way.
    pub fn image_part(&self, data: &[u8], path: &std::path::Path) -> Value {
        if self.accepts_images()
            && let Some(part) = crate::inputs::image_part(data)
        {
            return part;
        }
        json!({"type": "input_text", "text": self.local_image_note(&path.display().to_string())})
    }

    /// What the model reads instead of a native image part when it cannot take one.
    pub fn local_image_note(&self, path: &str) -> String {
        format!(
            "[harness] {} does not accept images natively. The attached image is saved at {path}. Inspect it locally with bash (for example python with Pillow, tesseract, or ffmpeg) or ask the person to switch to a vision model. Local processing is always an option.",
            self.model
        )
    }

    /// The block appended to the system prompt. It names the model and the protocol, and tells the model what it
    /// can actually receive; it never claims a capability the adapter cannot deliver.
    pub fn prompt_block(&self) -> String {
        let images = match self.images {
            Support::Yes => format!(
                "supported ({}); up to {} per message, {} bytes each",
                self.image_formats.join(", "),
                self.max_images,
                self.max_image_bytes
            ),
            Support::No => {
                "not accepted natively by this model; attachments are saved in the session and you can inspect them locally with bash (Pillow, tesseract, ffmpeg), or the person can switch to a vision model"
                    .to_string()
            }
            Support::Unknown => {
                "not advertised by the provider; an image is sent natively and may be rejected, and the saved file stays available for local inspection"
                    .to_string()
            }
        };
        let video = match self.video {
            Support::Yes => {
                "the model reports video input support, but this build does not attach video yet; ask for frames or a description"
                    .to_string()
            }
            _ => "not supported natively in this build; a video file stays a local path, and you can inspect frames or metadata with ffmpeg, or the person can switch to a model that takes video".to_string(),
        };
        let behavior = match self.images {
            Support::Yes => {
                "Images the person attaches are already in this conversation and you can see them.                  Look at an attached image yourself first: your reading is usually the fastest and the richest, and                  it is what the person expects. When the question is fine-grained (exact text, pixel coordinates,                  a measurement, a table), also inspect the saved file with bash (Pillow, tesseract, ffmpeg) and                  compare the two readings before answering; say so when they disagree.                  To view another image, add it as the image part named in the instruction above to the transcript.                  To show an image to the person, write it in the workspace and mention its path (the web page previews it)."
                    .to_string()
            }
            Support::No => {
                "Images the person attaches are saved as local files, and a note beside the message gives the path.                  Inspect them with bash (Pillow, tesseract, ffmpeg), or ask the person to switch to a vision model.                  Do not add an image part: this model will reject it."
                    .to_string()
            }
            Support::Unknown => {
                "Images are sent natively when attached; if the API rejects one, the harness removes it and keeps the                  saved file for local inspection. Look at the image yourself first; use bash for exact text or pixels.                  To view another image, add it as the image part named above."
                    .to_string()
            }
        };
        format!(
            "<capabilities>\nmodel: {} ({})\nimages: {images}\nvideo: {video}\naudio: {}\n{behavior}\n</capabilities>",
            self.model,
            self.provider.name(),
            self.audio.label()
        )
    }
}

/// The capabilities of the model in `cfg`.
pub fn resolve(cfg: &Config) -> ModelCapabilities {
    let model = cfg.model();
    let provider = ProviderKind::of(cfg).unwrap_or(ProviderKind::Responses);
    let max_image_bytes = cfg
        .number("image_max_bytes")
        .map_or(4_000_000, |n| n as usize)
        .max(1);
    let max_images = cfg
        .number("image_max_count")
        .map_or(8, |n| n as usize)
        .clamp(1, 64);
    let mut caps = ModelCapabilities {
        model: model.clone(),
        provider,
        images: Support::Unknown,
        video: Support::No,
        audio: Support::Unknown,
        image_formats: &IMAGE_FORMATS,
        max_image_bytes,
        max_images,
        source: "unknown",
    };
    if apply_config(cfg, &model, &mut caps) {
        caps.source = "config";
        return caps;
    }
    if let Some((images, video, audio, source)) = cached_modalities(&model) {
        caps.images = images;
        caps.video = video;
        caps.audio = audio;
        caps.source = source;
        return caps;
    }
    let (images, video, audio) = heuristic(&model);
    caps.images = images;
    caps.video = video;
    caps.audio = audio;
    caps.source = "built-in";
    caps
}

/// The capabilities for another model on the same connection, for a picker or a note.
pub fn for_model(cfg: &Config, model: &str) -> ModelCapabilities {
    let mut copy = cfg.clone();
    copy.set("model", json!(model));
    resolve(&copy)
}

fn apply_config(cfg: &Config, model: &str, caps: &mut ModelCapabilities) -> bool {
    let options = cfg
        .get("model_options")
        .as_object()
        .and_then(|m| m.get(model))
        .and_then(Value::as_object);
    let direct = cfg.get("model_capabilities").as_object();
    let by_model = direct.and_then(|m| m.get(model)).and_then(Value::as_object);
    let direct_current = direct.filter(|m| {
        ["images", "video", "audio", "max_images", "max_image_bytes"]
            .iter()
            .any(|k| m.contains_key(*k))
    });
    let Some(fields): Option<&Map<String, Value>> = options.or(by_model).or(direct_current) else {
        return false;
    };
    let mut found = false;
    for key in ["images", "video", "audio"] {
        if let Some(value) = fields.get(key).and_then(Support::parse) {
            match key {
                "images" => caps.images = value,
                "video" => caps.video = value,
                _ => caps.audio = value,
            }
            found = true;
        }
    }
    if let Some(n) = fields.get("max_images").and_then(Value::as_u64) {
        caps.max_images = (n as usize).clamp(1, 64);
        found = true;
    }
    if let Some(n) = fields.get("max_image_bytes").and_then(Value::as_u64) {
        caps.max_image_bytes = (n as usize).max(1);
        found = true;
    }
    found
}

fn cached_modalities(model: &str) -> Option<(Support, Support, Support, &'static str)> {
    let base = crate::pricing::base_model(model);
    let cache = settings::models_cache();
    let entries = cache.get("models").and_then(Value::as_object);
    if let Some(entries) = entries {
        for name in [model, base.as_str()] {
            if let Some(value) = entries
                .get(name)
                .and_then(|e| e.get("input_modalities"))
                .and_then(modalities)
            {
                return Some((value.0, value.1, value.2, "models.json"));
            }
        }
        // A provider or gateway may key the same model as `vendor/model`, `model:free`, or with a date suffix.
        // Match the final path segment, case-insensitively, then a date suffix, before giving up.
        for (key, entry) in entries {
            let short = key.rsplit('/').next().unwrap_or(key);
            let short = short.split(':').next().unwrap_or(short);
            for candidate in [model, base.as_str()] {
                if date_matches(short, candidate)
                    && let Some(value) = entry.get("input_modalities").and_then(modalities)
                {
                    return Some((value.0, value.1, value.2, "models.json"));
                }
            }
        }
    }
    for name in [model, base.as_str()] {
        if let Some(value) = modelmetadata::lookup(name)
            .get("input_modalities")
            .and_then(modalities)
        {
            return Some((value.0, value.1, value.2, "model-metadata.json"));
        }
    }
    None
}

/// `name` is `candidate`, `Candidate`, or `candidate-20250101` (a dated snapshot), not a longer different id.
fn date_matches(name: &str, candidate: &str) -> bool {
    if name.eq_ignore_ascii_case(candidate) {
        return true;
    }
    let Some(rest) = name.get(candidate.len()..) else {
        return false;
    };
    rest.starts_with('-') && !rest[1..].is_empty() && rest[1..].chars().all(|c| c.is_ascii_digit())
}

fn modalities(value: &Value) -> Option<(Support, Support, Support)> {
    let list = value.as_array()?;
    if list.is_empty() {
        return None;
    }
    let has = |name: &str| {
        list.iter()
            .any(|m| m.as_str().is_some_and(|s| s.eq_ignore_ascii_case(name)))
    };
    Some((
        if has("image") || has("images") {
            Support::Yes
        } else {
            Support::No
        },
        if has("video") {
            Support::Yes
        } else {
            Support::No
        },
        if has("audio") {
            Support::Yes
        } else {
            Support::No
        },
    ))
}

/// A deliberately small fallback for families whose vision support is well known. It only ever says **Yes**;
/// a family it does not recognise stays `Unknown`, because a hardcoded "no" would stop a model released later from
/// receiving an image. An authoritative "no" comes only from the provider, the catalog or an explicit override.
fn heuristic(model: &str) -> (Support, Support, Support) {
    let m = model.to_ascii_lowercase();
    let vision = [
        "gpt-4o",
        "gpt-4.1",
        "gpt-4-turbo",
        "gpt-5",
        "gpt-6",
        "chatgpt-4o",
        "o3",
        "o4",
        "claude-3",
        "claude-4",
        "claude-5",
        "claude-opus",
        "claude-sonnet",
        "claude-haiku",
        "gemini",
        "gemma-3",
        "pixtral",
        "llava",
        "bakllava",
        "qwen-vl",
        "qwen2.5-vl",
        "qwen3-vl",
        "glm-4v",
        "glm-4.5v",
        "internvl",
        "minicpm-v",
        "phi-3-vision",
        "phi-4-multimodal",
        "llama-3.2-vision",
        "llama-4",
        "deepseek-vl",
        "grok-vision",
        "grok-4",
        "molmo",
        "paligemma",
        "idefics",
        "florence",
        "vision",
        "-vl",
        "multimodal",
    ];
    if vision.iter().any(|name| m.contains(name)) {
        return (Support::Yes, Support::No, Support::Unknown);
    }
    (Support::Unknown, Support::Unknown, Support::Unknown)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(value: Value) -> Config {
        Config(value.as_object().cloned().unwrap_or_default())
    }

    #[test]
    fn known_vision_families_are_yes_and_known_text_only_families_are_no() {
        for model in [
            "gpt-4o",
            "gpt-5.2",
            "claude-sonnet-4-5",
            "gemini-2.5-pro",
            "pixtral-large",
            "qwen3-vl-235b",
            "gpt-6-astra",
        ] {
            assert_eq!(
                resolve(&config(json!({"model": model}))).images,
                Support::Yes,
                "{model}"
            );
        }
        // A hardcoded "no" is not authoritative: without provider/catalog data these stay unknown.
        for model in [
            "gpt-3.5-turbo",
            "claude-2.1",
            "deepseek-chat",
            "gpt-oss-120b",
        ] {
            assert_eq!(
                resolve(&config(json!({"model": model}))).images,
                Support::Unknown,
                "{model}"
            );
        }
        assert_eq!(
            resolve(&config(json!({"model": "nonesuch-model"}))).images,
            Support::Unknown
        );
    }

    #[test]
    fn the_catalog_shape_the_provider_writes_is_understood() {
        // `modalities.input` from models.dev is what sync_catalog stores as input_modalities.
        let (images, video, audio) = modalities(&json!(["text", "image", "pdf"])).expect("a list");
        assert_eq!(
            (images, video, audio),
            (Support::Yes, Support::No, Support::No)
        );
        let (images, video, audio) = modalities(&json!(["text"])).expect("a list");
        assert_eq!(
            (images, video, audio),
            (Support::No, Support::No, Support::No)
        );
    }

    #[test]
    fn models_json_is_authoritative_for_a_model_this_build_never_heard_of() {
        let scratch = crate::settings::test_home::scratch_home("caps-cache");
        let path = scratch.dir.join("home/models.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            r#"{"models":{"brand-new-model":{"input_modalities":["text","image","video"]}}}"#,
        )
        .unwrap();
        let caps = resolve(&config(json!({"model": "brand-new-model"})));
        assert_eq!(caps.images, Support::Yes);
        assert_eq!(caps.video, Support::Yes);
        assert_eq!(caps.audio, Support::No);
        assert_eq!(caps.source, "models.json");
        let _ = std::fs::remove_dir_all(&scratch.dir);
    }

    #[test]
    fn a_prefixed_or_dated_cache_key_still_matches() {
        let scratch = crate::settings::test_home::scratch_home("caps-match");
        let path = scratch.dir.join("home/models.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            r#"{"models":{
                "openrouter/anthropic/claude-sonnet-4-5":{"input_modalities":["text","image"]},
                "gpt-5.5-20260101":{"input_modalities":["text","image"]},
                "qwen/qwen3-vl:free":{"input_modalities":["text","image"]}
            }}"#,
        )
        .unwrap();
        for model in ["claude-sonnet-4-5", "gpt-5.5", "qwen3-vl"] {
            assert_eq!(
                resolve(&config(json!({"model": model}))).images,
                Support::Yes,
                "{model}"
            );
        }
        let _ = std::fs::remove_dir_all(&scratch.dir);
    }

    #[test]
    fn a_model_option_overrides_the_guess() {
        let caps = resolve(&config(json!({
            "model": "nonesuch-model",
            "model_options": {"nonesuch-model": {"images": true, "video": true, "max_images": 3}}
        })));
        assert_eq!(caps.images, Support::Yes);
        assert_eq!(caps.video, Support::Yes);
        assert_eq!(caps.max_images, 3);
        assert_eq!(caps.source, "config");
    }

    #[test]
    fn a_modalities_array_is_read() {
        let (images, video, audio) = modalities(&json!(["text", "image", "video"])).unwrap();
        assert_eq!(
            (images, video, audio),
            (Support::Yes, Support::Yes, Support::No)
        );
        assert_eq!(
            modalities(&json!(["text"])),
            Some((Support::No, Support::No, Support::No))
        );
    }

    #[test]
    fn an_image_part_is_native_or_a_local_note() {
        let png = b"\x89PNG\r\n\x1a\n";
        let path = std::path::Path::new("images/0001.png");
        let native = resolve(&config(json!({"model": "gpt-4o"}))).image_part(png, path);
        assert_eq!(native["type"], "input_image");
        let local = resolve(&config(json!({
            "model": "deepseek-chat",
            "model_capabilities": {"images": false}
        })))
        .image_part(png, path);
        assert_eq!(local["type"], "input_text");
        assert!(local["text"].as_str().unwrap().contains("images/0001.png"));
    }

    #[test]
    fn the_prompt_names_the_model_and_the_real_capabilities() {
        let caps = resolve(&config(json!({"model": "gpt-4o"})));
        let block = caps.prompt_block();
        assert!(block.contains("model: gpt-4o (openai-responses)"));
        assert!(block.contains("images: supported"));
        assert!(block.contains("video: not supported"));
        assert!(block.contains("png, jpeg, gif, webp"));
        assert!(block.contains("Look at an attached image yourself first"));
    }

    #[test]
    fn a_text_only_model_is_told_not_to_ask_for_images() {
        let caps = resolve(&config(json!({
            "model": "deepseek-chat",
            "model_capabilities": {"images": false}
        })));
        assert!(!caps.accepts_images());
        assert!(
            caps.prompt_block()
                .contains("not accepted natively by this model")
        );
        assert!(
            caps.local_image_note("images/0001.png")
                .contains("Local processing is always an option")
        );
    }
}

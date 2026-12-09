//! What the current model accepts as input, for the prompt and for the attachment gates.
//!
//! The source of truth is, in order: an explicit `model_options[model]` / `model_capabilities` override, the
//! `input_modalities` a catalog cached in models.json, the bundled model-metadata.json, and finally a small built-in
//! table of well-known vision families. Unknown is not the same as "no": an unadvertised model is allowed to try,
//! and the existing image-strip path handles an API that turns out to reject the part.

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
                "Images the person attaches are already in this conversation and you can see them. \
                 To view another image, add it as the image part named in the instruction above to the transcript. \
                 To show an image to the person, write it in the workspace and mention its path (the web page previews it)."
                    .to_string()
            }
            Support::No => {
                "Images the person attaches are saved as local files, and a note beside the message gives the path. \
                 Inspect them with bash (Pillow, tesseract, ffmpeg), or ask the person to switch to a vision model. \
                 Do not add an image part: this model will reject it."
                    .to_string()
            }
            Support::Unknown => {
                "Images are sent natively when attached; if the API rejects one, the harness removes it and keeps the \
                 saved file for local inspection. To view another image, add it as the image part named above."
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
    for name in [model, base.as_str()] {
        if let Some(value) = cache
            .get("models")
            .and_then(|m| m.get(name))
            .and_then(|e| e.get("input_modalities"))
            .and_then(modalities)
        {
            return Some((value.0, value.1, value.2, "models.json"));
        }
        if let Some(value) = modelmetadata::lookup(name)
            .get("input_modalities")
            .and_then(modalities)
        {
            return Some((value.0, value.1, value.2, "model-metadata.json"));
        }
    }
    None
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

/// A deliberately small fallback for the families whose vision support is not a guess. Unknown stays unknown;
/// a false "no" would stop a working model from receiving an image.
fn heuristic(model: &str) -> (Support, Support, Support) {
    let m = model.to_ascii_lowercase();
    let known_text_only = [
        "gpt-3.5",
        "text-davinci",
        "claude-2",
        "claude-instant",
        "deepseek-chat",
        "deepseek-reasoner",
        "deepseek-v3",
        "deepseek-v4",
        "deepseek-r1",
        "gpt-oss",
    ];
    if known_text_only.iter().any(|name| m.contains(name)) {
        return (Support::No, Support::No, Support::No);
    }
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
    (Support::Unknown, Support::No, Support::Unknown)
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
        for model in [
            "gpt-3.5-turbo",
            "claude-2.1",
            "deepseek-chat",
            "gpt-oss-120b",
        ] {
            assert_eq!(
                resolve(&config(json!({"model": model}))).images,
                Support::No,
                "{model}"
            );
        }
        assert_eq!(
            resolve(&config(json!({"model": "nonesuch-model"}))).images,
            Support::Unknown
        );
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
        let local = resolve(&config(json!({"model": "deepseek-chat"}))).image_part(png, path);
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
    }

    #[test]
    fn a_text_only_model_is_told_not_to_ask_for_images() {
        let caps = resolve(&config(json!({"model": "deepseek-chat"})));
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

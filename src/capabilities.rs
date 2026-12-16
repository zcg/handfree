//! What the current model accepts as input, for the prompt and for the attachment gates.
//!
//! What the provider and the catalog say is the source of truth: an explicit `model_options[model]` /
//! `model_capabilities` override, then the `input_modalities` the provider's model list and the catalog wrote into
//! models.json, then the bundled model-metadata.json. A name that matches none of them stays `unknown`; there is no
//! built-in family table guessing what a model released after this build can take. Nothing here makes a network
//! call: the picker and the catalog sync fill models.json, and the resolution runs at start and on a model switch.
//! Unknown is not the same as "no": an unadvertised model is allowed to try a native image, and the image-strip path
//! handles an API that rejects it.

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
    /// naming the saved file. `path` is `None` when the session could not keep the file: a model that takes
    /// images still gets the native part, and one that needs the file is told it was not saved rather than sent
    /// to a path that is not there.
    pub fn image_part(&self, data: &[u8], path: Option<&std::path::Path>) -> Value {
        if self.accepts_images()
            && let Some(part) = crate::inputs::image_part(data)
        {
            return part;
        }
        match path {
            Some(path) => {
                json!({"type": "input_text", "text": self.local_image_note(&path.display().to_string())})
            }
            None => json!({"type": "input_text", "text": self.unsaved_image_note()}),
        }
    }

    /// What the model reads instead of a native image part when it cannot take one.
    pub fn local_image_note(&self, path: &str) -> String {
        format!(
            "[harness] {} does not accept images natively. The attached image is saved at {path}. Inspect it locally with bash (for example python with Pillow, tesseract, or ffmpeg) or ask the person to switch to a vision model. Local processing is always an option.",
            self.model
        )
    }

    /// What the model reads when it cannot take a native image and the session could not keep the file: it must
    /// not be sent to a path that does not exist, and the person is the one who can attach it again.
    pub fn unsaved_image_note(&self) -> String {
        format!(
            "[harness] {} does not accept images natively, and the attached image could not be saved with the session. Tell the person it was not attached and ask them to attach it again (or to switch to a vision model); do not look for a file.",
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
    // The same budget the sender uses: clamped to the envelope, and zero or nothing means no limit rather than a
    // limit of one byte, which refused every picture the person dropped in.
    let max_image_bytes = crate::attachments::budget(cfg);
    // No more than one message can carry, whatever the model says: eight are what the envelope holds.
    let max_images = cfg
        .number("image_max_count")
        .map_or(crate::attachments::IMAGES_MAX, |n| n as usize)
        .clamp(1, crate::attachments::IMAGES_MAX);
    let mut caps = ModelCapabilities {
        model: model.clone(),
        provider,
        images: Support::Unknown,
        video: Support::Unknown,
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
    // No match anywhere: unknown. The model may still take an image; the API is the next authority.
    caps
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
                if name_matches(short, candidate)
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
    for (key, entry) in modelmetadata::bundled() {
        if [model, base.as_str()]
            .iter()
            .any(|candidate| name_matches(key, candidate))
            && let Some(value) = entry.get("input_modalities").and_then(modalities)
        {
            return Some((value.0, value.1, value.2, "model-metadata.json"));
        }
    }
    None
}

fn normalize_name(name: &str) -> String {
    let mut name = name.to_ascii_lowercase();
    if let Some(at) = name.find('@') {
        name.truncate(at);
    }
    if let Some(colon) = name.find(':') {
        name.truncate(colon);
    }
    name.replace(['.', '_'], "-")
        .trim_end_matches("-latest")
        .trim_matches('-')
        .to_string()
}

fn is_version_token(token: &str) -> bool {
    if token.chars().all(|c| c.is_ascii_digit()) {
        return true;
    }
    if let Some(rest) = token.strip_prefix('v') {
        return !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit());
    }
    if let Some(size) = token.strip_suffix(['b', 'm'])
        && !size.is_empty()
        && size.chars().all(|c| c.is_ascii_digit())
    {
        return true;
    }
    // `a22b`: the active-parameter count of a mixture-of-experts version.
    if let Some(rest) = token.strip_prefix('a')
        && let Some(size) = rest.strip_suffix('b')
    {
        return !size.is_empty() && size.chars().all(|c| c.is_ascii_digit());
    }
    matches!(
        token,
        "latest"
            | "preview"
            | "exp"
            | "experimental"
            | "instruct"
            | "thinking"
            | "reasoning"
            | "chat"
    )
}

/// Whether a catalog key names the same model: exact, case-insensitive, or a version of it.
///
/// A version may add numeric/date tokens (`-20250929`, `-v2`, `-235b`), `latest`, `preview`, `exp`, `instruct`,
/// `thinking` or `chat`. A word that changes what the model accepts, such as `mini`, `vision` or `audio`, does not
/// match: the specific entry is then used, or the model stays unknown.
fn name_matches(name: &str, candidate: &str) -> bool {
    if name.eq_ignore_ascii_case(candidate) {
        return true;
    }
    let name = normalize_name(name);
    let candidate = normalize_name(candidate);
    if name == candidate {
        return true;
    }
    let a: Vec<&str> = name.split('-').filter(|t| !t.is_empty()).collect();
    let b: Vec<&str> = candidate.split('-').filter(|t| !t.is_empty()).collect();
    let (short, long) = if a.len() <= b.len() {
        (&a, &b)
    } else {
        (&b, &a)
    };
    let mut at = 0;
    for token in short {
        let Some(found) = long[at..].iter().position(|t| t == token) else {
            return false;
        };
        at += found + 1;
    }
    long.iter()
        .filter(|token| !short.contains(token))
        .all(|token| is_version_token(token))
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

#[cfg(test)]
mod tests {
    use super::*;

    fn config(value: Value) -> Config {
        Config(value.as_object().cloned().unwrap_or_default())
    }

    #[test]
    fn without_local_data_every_model_is_unknown() {
        // No built-in family table: the provider/catalog is the authority, and the API is the final one.
        let scratch = crate::settings::test_home::scratch_home("caps-none");
        for model in [
            "gpt-4o",
            "gpt-5.2",
            "claude-sonnet-4-5",
            "gemini-2.5-pro",
            "deepseek-chat",
            "gpt-3.5-turbo",
            "nonesuch-model",
        ] {
            assert_eq!(
                resolve(&config(json!({"model": model}))).images,
                Support::Unknown,
                "{model}"
            );
        }
        let _ = std::fs::remove_dir_all(&scratch.dir);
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
    fn names_match_through_versions_but_not_through_capability_words() {
        assert!(name_matches("gpt-5-20260101", "gpt-5"));
        assert!(name_matches("gpt-5.2", "gpt-5"));
        assert!(name_matches(
            "claude-sonnet-4-5-20250929",
            "claude-sonnet-4.5"
        ));
        assert!(name_matches("deepseek-v4-1-flash", "deepseek-v4-flash"));
        assert!(name_matches("qwen3-vl-235b-a22b", "qwen3-vl"));
        assert!(name_matches("qwen3-vl:free", "qwen3-vl"));
        assert!(!name_matches("gpt-4o-mini", "gpt-4o"));
        assert!(!name_matches(
            "deepseek-v4-flash-vision-exp",
            "deepseek-v4-flash"
        ));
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
        let native = resolve(&config(json!({
            "model": "gpt-4o",
            "model_capabilities": {"images": true}
        })))
        .image_part(png, Some(path));
        assert_eq!(native["type"], "input_image");
        let local = resolve(&config(json!({
            "model": "deepseek-chat",
            "model_capabilities": {"images": false}
        })))
        .image_part(png, Some(path));
        assert_eq!(local["type"], "input_text");
        assert!(local["text"].as_str().unwrap().contains("images/0001.png"));
    }

    #[test]
    fn an_image_that_could_not_be_saved_is_not_named_by_a_made_up_path() {
        let png = b"\x89PNG\r\n\x1a\n";
        let native = resolve(&config(json!({
            "model": "gpt-4o",
            "model_capabilities": {"images": true}
        })))
        .image_part(png, None);
        assert_eq!(
            native["type"], "input_image",
            "the model still gets the picture"
        );
        let local = resolve(&config(json!({
            "model": "deepseek-chat",
            "model_capabilities": {"images": false}
        })))
        .image_part(png, None);
        assert_eq!(local["type"], "input_text");
        let note = local["text"].as_str().unwrap();
        assert!(note.contains("could not be saved"), "{note}");
        assert!(
            !note.contains("images/"),
            "never names a file that is not there: {note}"
        );
    }

    #[test]
    fn the_prompt_names_the_model_and_the_real_capabilities() {
        let caps = resolve(&config(json!({
            "model": "gpt-4o",
            "model_capabilities": {"images": true}
        })));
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

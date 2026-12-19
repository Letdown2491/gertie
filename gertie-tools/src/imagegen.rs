//! `generate_image`: draw a picture from a text prompt, through an
//! OpenAI-compatible image endpoint the user configured (`output =
//! "image"` on an `[[endpoints]]` entry).
//!
//! The tool is config-decided: with no image endpoint it stays out of
//! the list ([`Tool::offered`]), so a chat that has no image model
//! never sees a tool that can only fail. It writes the picture under
//! the workspace (`.gertie/images/`) so the user can open it, names the
//! file in its text, and hands the fitted pixels to the model through
//! [`Tool::run_with_images`], the same channel `screenshot` and
//! `read_file` use.
//!
//! Boring choices: the request is the plain `/images/generations` shape
//! every OpenAI-compatible server speaks, `n = 1`, and `b64_json` is
//! asked for so the picture arrives in the answer rather than behind a
//! second fetch. A server that returns a `url` instead is followed
//! once, that URL is the endpoint's own storage, not something the
//! model chose.

use gertie_core::{Tool, ToolCall, ToolResult, WorkerProgress};
use serde::Deserialize;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::time::Duration;

/// A picture may take a while to render; a chat model's 30 s fetch
/// timeout is too short for a large one.
const GENERATE_TIMEOUT: Duration = Duration::from_secs(120);

/// One prompt, at most: past this it is pasted documents, not a
/// description, and the model was asked for a picture.
const PROMPT_CAP: usize = 4000;

/// The largest picture taken, and the largest answer carrying one
/// (base64 grows it by a third, plus the JSON around it).
const MAX_PICTURE: u64 = crate::images::MAX_IMAGE_BYTES;
const MAX_ANSWER: u64 = MAX_PICTURE / 3 * 4 + 1024 * 1024;

/// The endpoint the tool talks to, already resolved: plain fields,
/// because `gertie-tools` does not depend on `gertie-providers`.
#[derive(Clone, Debug)]
pub struct ImageEndpoint {
    pub base_url: String,
    pub model: String,
    pub api_key: Option<String>,
    /// "openai" (the only wired images protocol), "anthropic" or
    /// "replay". The others answer with a clear error.
    pub wire: String,
}

pub struct GenerateImage {
    endpoint: Option<ImageEndpoint>,
    root: PathBuf,
}

impl GenerateImage {
    /// `endpoint` is None when no image model is configured; the tool
    /// then stays out of the list, so this branch is never reached in
    /// a turn, only kept honest by a test.
    pub fn new(endpoint: Option<ImageEndpoint>, root: &Path) -> Self {
        Self {
            endpoint,
            root: root.into(),
        }
    }
}

#[derive(Deserialize)]
struct Args {
    prompt: String,
    /// The picture's shape, e.g. "1024x1024". Server default when
    /// absent.
    #[serde(default)]
    size: Option<String>,
}

/// One image the server returned.
#[derive(Deserialize)]
struct Datum {
    #[serde(default)]
    b64_json: Option<String>,
    #[serde(default)]
    url: Option<String>,
    /// The prompt the server actually used, when it rewrote it.
    #[serde(default)]
    revised_prompt: Option<String>,
}

#[derive(Deserialize)]
struct Response {
    #[serde(default)]
    data: Vec<Datum>,
    /// The OpenAI-shaped error object, when the server refused.
    #[serde(default)]
    error: Option<serde_json::Value>,
}

impl Tool for GenerateImage {
    fn name(&self) -> &'static str {
        "generate_image"
    }

    fn description(&self) -> String {
        // The model is named so the prompt can be written for it: a
        // model knows what flux or gpt-image is good at better than a
        // fixed note here would.
        let model = self
            .endpoint
            .as_ref()
            .map(|endpoint| format!(" The image model is `{}`.", endpoint.model))
            .unwrap_or_default();
        format!(
            "Generate an image from a text prompt and save it to the workspace. \
             Use when the user asks for a picture, icon, illustration or logo, or \
             when a picture is what the work needs (an icon for a site you are \
             building).{model} One call draws one picture; for variants, call it \
             once per variant, as many as the user asked for. Write the prompt \
             for this model: subject, style, composition, and any text the \
             picture must contain. The picture shows in the chat under the call; \
             returns the saved file's path."
        )
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "prompt": {
                    "type": "string",
                    "description": "what to draw, in detail: subject, style, lighting, colors"
                },
                "size": {
                    "type": "string",
                    "description": "the picture's shape, e.g. \"1024x1024\", \"1792x1024\" (wide), \"1024x1792\" (tall). Blank: the server's default"
                }
            },
            "required": ["prompt"]
        })
    }

    /// It writes a file into the workspace, so it faces the gate like
    /// any other write; the card is where the user reads the prompt
    /// before money is spent on it.
    fn mutates(&self) -> bool {
        true
    }

    /// Out of the list until an image model is configured: the same
    /// honesty `web_search` keeps when no backend resolves.
    fn offered(&self) -> bool {
        self.endpoint.is_some()
    }

    fn run<'a>(
        &'a self,
        arguments: &'a str,
    ) -> Pin<Box<dyn std::future::Future<Output = ToolResult> + Send + 'a>> {
        Box::pin(async move { self.draw(arguments).await.map(|(text, _)| text) })
    }

    fn run_with_images<'a>(
        &'a self,
        call: &'a ToolCall,
        _progress: &'a WorkerProgress,
        _turn_token: Option<gertie_core::TurnToken>,
    ) -> Pin<Box<dyn std::future::Future<Output = (ToolResult, Vec<String>)> + Send + 'a>> {
        Box::pin(async move {
            match self.draw(&call.arguments).await {
                Ok((text, images)) => (Ok(text), images),
                Err(error) => (Err(error), Vec::new()),
            }
        })
    }
}

impl GenerateImage {
    async fn draw(&self, arguments: &str) -> Result<(String, Vec<String>), String> {
        let endpoint = self.endpoint.clone();
        let root = self.root.clone();
        let arguments = arguments.to_string();
        crate::off_thread(move || generate(endpoint.as_ref(), &root, &arguments))
            .await
            .unwrap_or_else(|_| Err("generate_image thread panicked".into()))
    }
}

fn generate(
    endpoint: Option<&ImageEndpoint>,
    root: &Path,
    arguments: &str,
) -> Result<(String, Vec<String>), String> {
    let Some(endpoint) = endpoint else {
        return Err(
            "no image model configured. Add an [[endpoints]] entry with output = \"image\":\n\
             \x20 [[endpoints]]\n\
             \x20 name = \"images\"\n\
             \x20 base_url = \"https://api.openai.com/v1\"\n\
             \x20 model = \"gpt-image-1\"\n\
             \x20 output = \"image\"\n\
             \x20 api_key_env = \"OPENAI_API_KEY\""
                .into(),
        );
    };
    if !endpoint.wire.eq_ignore_ascii_case("openai") {
        return Err(format!(
            "generate_image speaks the openai images API; endpoint {} uses the {} wire, \
             which has no image generation here",
            endpoint.model, endpoint.wire
        ));
    }
    let args: Args = crate::parse(arguments, "generate_image")?;
    let prompt = args.prompt.trim();
    if prompt.is_empty() {
        return Err("generate_image: prompt is empty".into());
    }
    if prompt.chars().count() > PROMPT_CAP {
        return Err(format!(
            "generate_image: prompt is too long ({} chars, cap {PROMPT_CAP})",
            prompt.chars().count()
        ));
    }

    let url = format!(
        "{}/images/generations",
        endpoint.base_url.trim_end_matches('/')
    );
    let mut body = serde_json::json!({
        "model": endpoint.model,
        "prompt": prompt,
        "n": 1,
        "response_format": "b64_json",
    });
    if let Some(size) = args
        .size
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if !valid_size(size) {
            return Err(format!(
                "generate_image: size {size:?} is not WIDTHxHEIGHT (e.g. 1024x1024)"
            ));
        }
        body["size"] = serde_json::Value::String(size.to_string());
    }

    let client = reqwest::blocking::Client::builder()
        .timeout(GENERATE_TIMEOUT)
        .build()
        .map_err(|error| format!("generate_image: {error}"))?;
    // The endpoint, the model and (only) whether a key resolved: enough
    // to point at the right config entry without ever echoing a secret.
    let context = format!(
        "{} (model {}, {})",
        endpoint.base_url.trim_end_matches('/'),
        endpoint.model,
        if endpoint.api_key.is_some() {
            "key present"
        } else {
            "no key resolved: set api_key or api_key_env on this endpoint"
        }
    );
    let mut request = client.post(&url).json(&body);
    if let Some(key) = &endpoint.api_key {
        request = request.bearer_auth(key);
    }
    let response = request.send().map_err(|error| {
        format!("generate_image: request to {url} failed ({error}) [{context}]")
    })?;
    let status = response.status();
    let text = read_capped(response, MAX_ANSWER)?;
    let text = String::from_utf8_lossy(&text);
    let parsed: Response = serde_json::from_str(&text).map_err(|error| {
        if status.is_success() {
            format!("generate_image: the answer did not parse ({error})")
        } else {
            http_error(status.as_u16(), &text, &endpoint.base_url, &context)
        }
    })?;
    if let Some(error) = &parsed.error {
        return Err(format!(
            "generate_image: {} [{context}]",
            error_message(error)
        ));
    }
    if !status.is_success() {
        return Err(http_error(
            status.as_u16(),
            &text,
            &endpoint.base_url,
            &context,
        ));
    }
    let datum = parsed
        .data
        .into_iter()
        .next()
        .ok_or("generate_image: the answer carried no image")?;

    let bytes = match (datum.b64_json, datum.url) {
        (Some(encoded), _) => {
            use base64::Engine as _;
            base64::engine::general_purpose::STANDARD
                .decode(encoded.trim())
                .map_err(|error| {
                    format!("generate_image: the image data did not decode ({error})")
                })?
        }
        (None, Some(url)) => fetch_image(&endpoint.base_url, &url)?,
        (None, None) => return Err("generate_image: the answer carried no image data".into()),
    };

    // Decoded before it is saved: an answer that isn't a picture leaves
    // no file behind.
    let fitted = crate::images::fit(&bytes)
        .map_err(|error| format!("generate_image: the picture didn't decode ({error})"))?;
    let path = save(root, &bytes)?;
    let mut text = format!(
        "Generated an image ({}).\n{SAVED}{}\n",
        fitted.describe(),
        path.display()
    );
    if let Some(revised) = datum.revised_prompt.filter(|p| !p.trim().is_empty()) {
        text.push_str(&format!("The model drew: {revised}"));
    }
    Ok((text, vec![fitted.data_url]))
}

/// The line of a result that names the saved picture: the chat reads
/// the path after it, to the end of the line, and draws that file in
/// the call's card rather than the copy made for the model.
pub const SAVED: &str = "Saved to: ";

/// The saved picture a `generate_image` result names, when it has one.
pub fn saved_path(result: &str) -> Option<PathBuf> {
    result
        .lines()
        .find_map(|line| line.strip_prefix(SAVED))
        .map(str::trim)
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
}

/// A failed answer, said plainly. A 404 almost always means the base
/// URL is missing its version segment: some servers (ppq) answer chat at
/// both `/chat/completions` and `/v1/chat/completions` but draw only under
/// `/v1`, so a base URL that works for chat can still miss here.
fn http_error(status: u16, text: &str, base_url: &str, context: &str) -> String {
    let mut message = format!(
        "generate_image: HTTP {status} ({}) [{context}]",
        first_line(text)
    );
    let base = base_url.trim_end_matches('/');
    if status == 404 && !base.ends_with("/v1") {
        message.push_str(&format!(
            " This server has no {base}/images/generations. Most put it under /v1: \
             try base_url = \"{base}/v1\" on this endpoint."
        ));
    }
    message
}

/// WIDTHxHEIGHT, both plain integers, neither zero. Anything else is a
/// typo the server would reject after a round trip (and a charge).
fn valid_size(size: &str) -> bool {
    match size.split_once(['x', 'X']) {
        Some((width, height)) => {
            let parse = |part: &str| part.trim().parse::<u32>().ok().filter(|n| *n > 0);
            parse(width).is_some() && parse(height).is_some()
        }
        None => false,
    }
}

/// Writes the picture under the workspace's `.gertie/images`, named by
/// the clock, with the extension the bytes' own magic number asks for.
/// Through the same gate as every other write: a `.gertie/images` that
/// is a link out of the workspace is refused, not followed.
fn save(root: &Path, bytes: &[u8]) -> Result<PathBuf, String> {
    let dir = crate::resolve(root, ".gertie/images")
        .map_err(|error| format!("generate_image: {error}"))?;
    std::fs::create_dir_all(&dir)
        .map_err(|error| format!("generate_image: can't create {} ({error})", dir.display()))?;
    let path = dir.join(format!(
        "image-{}.{}",
        crate::unique_stamp(),
        extension(bytes)
    ));
    use std::io::Write as _;
    crate::open_write_trunc_nofollow(&path, "generate_image")?
        .write_all(bytes)
        .map_err(|error| {
            format!(
                "generate_image: writing {} failed ({error})",
                path.display()
            )
        })?;
    Ok(path)
}

/// The extension from the bytes' magic number; "png" when nothing
/// matches, the format the request asks for and the one `fit` reads.
fn extension(bytes: &[u8]) -> &'static str {
    match bytes {
        [0x89, b'P', b'N', b'G', ..] => "png",
        [0xFF, 0xD8, 0xFF, ..] => "jpg",
        [b'G', b'I', b'F', b'8', ..] => "gif",
        [
            b'R',
            b'I',
            b'F',
            b'F',
            _,
            _,
            _,
            _,
            b'W',
            b'E',
            b'B',
            b'P',
            ..,
        ] => "webp",
        _ => "png",
    }
}

/// Follows a `url` the endpoint returned (its own storage, not a
/// model-chosen target) with one GET, without the key. A server on the
/// open web may only point at the open web, redirects included; one on
/// this machine or network may point at its own.
fn fetch_image(base_url: &str, url: &str) -> Result<Vec<u8>, String> {
    let failed = |error: String| format!("generate_image: fetching the image failed ({error})");
    let parse = |url: &str| {
        url.parse::<reqwest::Url>()
            .map_err(|e| failed(e.to_string()))
    };
    let target = parse(url)?;
    if !matches!(target.scheme(), "http" | "https") {
        return Err(failed(format!("{}: is not a web address", target.scheme())));
    }
    let allow_private = crate::web::WebFetch::check_target(&parse(base_url)?, false).is_err();
    crate::web::WebFetch::check_target(&target, allow_private).map_err(failed)?;
    let client = reqwest::blocking::Client::builder()
        .timeout(GENERATE_TIMEOUT)
        .redirect(reqwest::redirect::Policy::custom(crate::web::redirect_hop))
        .dns_resolver(std::sync::Arc::new(crate::web::PublicDnsOnly {
            allow_private,
        }))
        .build()
        .map_err(|error| failed(error.to_string()))?;
    let response = client
        .get(target)
        .send()
        .map_err(|error| failed(error.to_string()))?;
    if !response.status().is_success() {
        return Err(failed(format!("HTTP {}", response.status())));
    }
    read_capped(response, MAX_PICTURE)
}

/// A body, refused once it passes `cap` bytes: a server can't fill the
/// memory.
fn read_capped(response: impl std::io::Read, cap: u64) -> Result<Vec<u8>, String> {
    use std::io::Read as _;
    let mut body = Vec::new();
    response
        .take(cap + 1)
        .read_to_end(&mut body)
        .map_err(|error| format!("generate_image: reading the answer failed ({error})"))?;
    if body.len() as u64 > cap {
        return Err(format!(
            "generate_image: the answer is over {} MB, the most taken",
            cap / (1024 * 1024)
        ));
    }
    Ok(body)
}

/// A server error's message: `{"message": ...}`, else its JSON.
fn error_message(error: &serde_json::Value) -> String {
    error
        .get("message")
        .and_then(|message| message.as_str())
        .map(str::to_string)
        .unwrap_or_else(|| error.to_string())
        .chars()
        .take(500)
        .collect()
}

/// The first non-empty line of a body, for an error that isn't JSON.
fn first_line(text: &str) -> String {
    let line = text
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("");
    line.chars().take(200).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// ppq answers chat without /v1 but draws only under it: the 404
    /// says which base_url to try, and only when /v1 is missing.
    #[test]
    fn a_404_without_v1_names_the_base_url_to_try() {
        let message = http_error(404, "<!DOCTYPE html>", "https://api.ppq.ai/", "ctx");
        assert!(message.contains("try base_url = \"https://api.ppq.ai/v1\""));

        let with_v1 = http_error(404, "not found", "https://api.ppq.ai/v1", "ctx");
        assert!(!with_v1.contains("try base_url"));

        let other = http_error(500, "boom", "https://api.ppq.ai", "ctx");
        assert!(!other.contains("try base_url"));
    }

    /// A planted `.gertie/images` link can't carry the write out of the
    /// workspace.
    #[test]
    fn a_picture_is_never_saved_through_a_link_out_of_the_workspace() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join(".gertie")).unwrap();
        std::os::unix::fs::symlink(outside.path(), root.path().join(".gertie/images")).unwrap();
        let error = save(root.path(), b"x").unwrap_err();
        assert!(error.contains("escapes the workspace"), "{error}");
        assert_eq!(std::fs::read_dir(outside.path()).unwrap().count(), 0);

        let plain = tempfile::tempdir().unwrap();
        assert!(save(plain.path(), b"x").unwrap().is_file());
    }

    /// A server on the web can't send gertie to this machine or its
    /// network, and no server can send it to a file.
    #[test]
    fn an_image_url_stays_on_the_web() {
        let web = "https://93.184.216.34/v1";
        for url in [
            "http://127.0.0.1:1/a.png",
            "http://169.254.169.254/latest",
            "http://localhost:1/a.png",
        ] {
            let error = fetch_image(web, url).unwrap_err();
            assert!(error.contains("private-network"), "{url}: {error}");
        }
        assert!(
            fetch_image(web, "file:///etc/passwd")
                .unwrap_err()
                .contains("not a web address")
        );
        // A local server's own address is dialed (nobody answers here).
        let local = fetch_image("http://127.0.0.1:1/v1", "http://127.0.0.1:1/a.png").unwrap_err();
        assert!(!local.contains("private-network"), "{local}");
    }

    #[test]
    fn an_oversized_answer_is_refused() {
        assert_eq!(read_capped(&b"1234"[..], 4).unwrap(), b"1234");
        assert!(
            read_capped(&b"12345"[..], 4)
                .unwrap_err()
                .contains("the most taken")
        );
    }

    fn tool() -> GenerateImage {
        GenerateImage::new(
            Some(ImageEndpoint {
                base_url: "http://127.0.0.1:1/v1".into(),
                model: "m".into(),
                api_key: None,
                wire: "openai".into(),
            }),
            Path::new("/tmp"),
        )
    }

    /// The description names the model, so the prompt is written for
    /// it, and says a variant is a call of its own.
    #[test]
    fn the_description_names_the_model() {
        let description = tool().description();
        assert!(
            description.contains("The image model is `m`."),
            "{description}"
        );
        assert!(description.contains("once per variant"), "{description}");
    }

    /// Unconfigured: out of the list, and its run says how to fix it
    /// rather than failing obscurely.
    #[test]
    fn no_endpoint_means_offered_false() {
        let none = GenerateImage::new(None, Path::new("/tmp"));
        assert!(!none.offered());
        let error = generate(None, Path::new("/tmp"), r#"{"prompt":"a cat"}"#).unwrap_err();
        assert!(error.contains("output = \"image\""), "{error}");
    }

    #[test]
    fn configured_means_offered_true_and_mutating() {
        let tool = tool();
        assert!(tool.offered());
        assert!(tool.mutates());
    }

    #[test]
    fn a_non_openai_wire_is_refused_by_name() {
        let endpoint = ImageEndpoint {
            wire: "anthropic".into(),
            ..match tool().endpoint.clone() {
                Some(endpoint) => endpoint,
                None => unreachable!(),
            }
        };
        let error = generate(Some(&endpoint), Path::new("/tmp"), r#"{"prompt":"x"}"#).unwrap_err();
        assert!(error.contains("openai images API"), "{error}");
    }

    #[test]
    fn the_prompt_must_be_present_and_bounded() {
        let endpoint = tool().endpoint.clone().unwrap();
        let empty = generate(Some(&endpoint), Path::new("/tmp"), r#"{"prompt":"  "}"#).unwrap_err();
        assert!(empty.contains("empty"), "{empty}");
        let long = format!(r#"{{"prompt":"{}"}}"#, "x".repeat(PROMPT_CAP + 1));
        let error = generate(Some(&endpoint), Path::new("/tmp"), &long).unwrap_err();
        assert!(error.contains("too long"), "{error}");
    }

    #[test]
    fn the_size_must_be_width_by_height() {
        assert!(valid_size("1024x1024"));
        assert!(valid_size("1792X1024"));
        assert!(!valid_size("1024"));
        assert!(!valid_size("1024x"));
        assert!(!valid_size("big"));
        assert!(!valid_size("0x100"));
        let endpoint = tool().endpoint.clone().unwrap();
        let error = generate(
            Some(&endpoint),
            Path::new("/tmp"),
            r#"{"prompt":"a cat","size":"huge"}"#,
        )
        .unwrap_err();
        assert!(error.contains("WIDTHxHEIGHT"), "{error}");
    }

    #[test]
    fn the_extension_follows_the_magic_number() {
        assert_eq!(extension(&[0x89, b'P', b'N', b'G', 0x0D]), "png");
        assert_eq!(extension(&[0xFF, 0xD8, 0xFF, 0xE0]), "jpg");
        assert_eq!(extension(b"GIF89a"), "gif");
        assert_eq!(extension(b"RIFF\x00\x00\x00\x00WEBPVP8 "), "webp");
        assert_eq!(extension(b"??"), "png");
    }
}

//! GIF picker backend: GIPHY search (the user's own API key, `platform::giphy_key`) and the
//! pieces for sending a GIF as a looping WhatsApp video.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, anyhow, bail};
use serde_json::Value;
use whatsapp_rust::http::HttpRequest;
use whatsapp_rust::prelude::{MessageField, wa};

use super::{Backend, UiEvent, Uploaded};

const API: &str = "https://api.giphy.com/v1/gifs";
pub const PAGE_SIZE: u32 = 24;
/// Largest GIF video the backend will fetch and upload.
pub const MAX_MP4_BYTES: usize = 15 * 1024 * 1024;
/// Largest still frame fetched for the thumbnail.
pub const MAX_STILL_BYTES: usize = 4 * 1024 * 1024;
const MISSING_KEY_MESSAGE: &str = "Add a GIPHY API key in Settings to use GIFs";

/// What the GIF picker asks GIPHY for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GifQuery {
    Trending,
    Search(String),
}

/// One GIPHY result, as the UI shows it and `Command::SendGif` sends it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GifItem {
    pub id: String,
    pub title: String,
    /// Animated grid preview (`fixed_width.webp`, falling back to `.url`).
    pub preview_url: String,
    pub preview_w: u32,
    pub preview_h: u32,
    /// Still frame (`fixed_width_still.url`), also the source of the message thumbnail.
    pub still_url: String,
    /// What gets uploaded (`original.mp4`, falling back to `fixed_width.mp4`).
    pub mp4_url: String,
    pub width: u32,
    pub height: u32,
}

/// One parsed page of results.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GifPage {
    pub items: Vec<GifItem>,
    /// Offset of the next page; None at the end.
    pub next_offset: Option<u32>,
}

fn percent_encode(s: &str) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(b));
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

/// The GIPHY request URL. No `bundle` parameter: the documented `messaging_non_clips` bundle
/// omits the `fixed_width_still` rendition the thumbnail needs.
pub fn request_url(api_key: &str, query: &GifQuery, offset: u32) -> String {
    let common = format!(
        "api_key={}&limit={PAGE_SIZE}&offset={offset}&rating=pg-13",
        percent_encode(api_key)
    );
    match query {
        GifQuery::Trending => format!("{API}/trending?{common}"),
        GifQuery::Search(q) => format!("{API}/search?q={}&{common}", percent_encode(q.trim())),
    }
}

/// GIPHY sends numbers as strings.
fn number(v: &Value) -> Option<u32> {
    match v {
        Value::String(s) => s.parse().ok(),
        other => other.as_u64().and_then(|n| u32::try_from(n).ok()),
    }
}

fn text<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key)?.as_str().filter(|s| !s.is_empty())
}

fn item_of(gif: &Value) -> Option<GifItem> {
    let id = text(gif, "id")?.to_owned();
    let images = gif.get("images")?;
    let fixed = images.get("fixed_width");
    let original = images.get("original");
    let original_mp4 = images.get("original_mp4");

    let preview_url = fixed.and_then(|f| text(f, "webp").or_else(|| text(f, "url")))?.to_owned();
    let still_url = images
        .get("fixed_width_still")
        .and_then(|s| text(s, "url"))
        .or_else(|| fixed.and_then(|f| text(f, "url")))?
        .to_owned();
    let mp4_url = [original, original_mp4, fixed]
        .into_iter()
        .flatten()
        .find_map(|r| text(r, "mp4"))?
        .to_owned();
    let preview_w = fixed.and_then(|f| number(f.get("width")?)).unwrap_or(0);
    let preview_h = fixed.and_then(|f| number(f.get("height")?)).unwrap_or(0);
    let (width, height) = [original, original_mp4, fixed]
        .into_iter()
        .flatten()
        .find_map(|r| Some((number(r.get("width")?)?, number(r.get("height")?)?)))
        .unwrap_or((preview_w, preview_h));
    Some(GifItem {
        id,
        title: text(gif, "title").unwrap_or_default().to_owned(),
        preview_url,
        preview_w,
        preview_h,
        still_url,
        mp4_url,
        width,
        height,
    })
}

/// Parse a trending/search response; entries without usable renditions are skipped.
pub fn parse_response(body: &[u8]) -> anyhow::Result<GifPage> {
    let json: Value = serde_json::from_slice(body).context("unreadable GIPHY response")?;
    let data = json.get("data").and_then(Value::as_array).ok_or_else(|| anyhow!("unexpected GIPHY response"))?;
    let items = data.iter().filter_map(item_of).collect();
    let page = json.get("pagination");
    let field = |k: &str| page.and_then(|p| p.get(k)).and_then(Value::as_u64);
    let next = field("offset").unwrap_or(0) + field("count").unwrap_or(data.len() as u64);
    let next_offset = (field("count").unwrap_or(1) > 0 && next < field("total_count").unwrap_or(0))
        .then(|| u32::try_from(next).ok())
        .flatten();
    Ok(GifPage { items, next_offset })
}

/// Media only ever comes from GIPHY's CDN.
fn is_giphy_url(url: &str) -> bool {
    url.strip_prefix("https://")
        .and_then(|rest| rest.split(['/', '?', '#']).next())
        .is_some_and(|host| host == "giphy.com" || host.ends_with(".giphy.com"))
}

/// GET a GIPHY media file, at most `cap` bytes.
pub async fn fetch_media(b: &Backend, url: &str, cap: usize) -> anyhow::Result<Vec<u8>> {
    if !is_giphy_url(url) {
        bail!("Not a GIPHY media URL");
    }
    let res = b
        .client
        .http_client()
        .execute(HttpRequest::get(url))
        .await
        .map_err(|_| anyhow!("Could not download the GIF. Check your connection and try again."))?;
    if res.status_code != 200 {
        bail!("Could not download the GIF (HTTP {})", res.status_code);
    }
    if res.body.len() > cap {
        bail!("This GIF is too large to send");
    }
    Ok(res.body)
}

static MISSING_KEY_SHOWN: AtomicBool = AtomicBool::new(false);

/// Answer a `Command::GifSearch`: always exactly one `GifResults` (empty on failure), plus
/// an `Error` for a missing/rejected key.
pub async fn search(b: &Arc<Backend>, req: u64, query: GifQuery, offset: u32) {
    let empty = || UiEvent::GifResults { req, offset, items: Vec::new(), next_offset: None };
    let Some(key) = crate::platform::giphy_key() else {
        b.ui.send(empty());
        if !MISSING_KEY_SHOWN.swap(true, Ordering::Relaxed) {
            b.ui.send(UiEvent::Error(MISSING_KEY_MESSAGE.to_owned()));
        }
        return;
    };
    let url = request_url(&key, &query, offset);
    let response = b.client.http_client().execute(HttpRequest::get(url)).await;
    let page = match response {
        Ok(res) if res.status_code == 200 => parse_response(&res.body).map_err(|e| format!("{e:#}")),
        Ok(res) if matches!(res.status_code, 401 | 403) => Err("GIPHY rejected the API key".to_owned()),
        Ok(res) if res.status_code == 429 => Err("GIPHY rate limit reached; try again later".to_owned()),
        Ok(res) => Err(format!("GIPHY returned HTTP {}", res.status_code)),
        // Transport errors may quote the request URL, which carries the key.
        Err(e) => Err(format!("Could not reach GIPHY: {}", e.to_string().replace(&key, "***"))),
    };
    match page {
        Ok(GifPage { items, next_offset }) => {
            b.ui.send(UiEvent::GifResults { req, offset, items, next_offset });
        }
        Err(message) => {
            log::warn!("GIF search failed: {message}");
            b.ui.send(empty());
            b.ui.send(UiEvent::Error(message));
        }
    }
}

/// The looping video message for an uploaded GIF.
pub fn video_message(
    upload: Uploaded,
    item: &GifItem,
    thumbnail: Option<Vec<u8>>,
    caption: Option<String>,
    context: Option<wa::ContextInfo>,
) -> wa::Message {
    let mut video = wa::message::VideoMessage::default();
    video.url = Some(upload.url);
    video.direct_path = Some(upload.direct_path);
    video.media_key = Some(upload.media_key.to_vec());
    video.file_sha256 = Some(upload.file_sha256.to_vec());
    video.file_enc_sha256 = Some(upload.file_enc_sha256.to_vec());
    video.file_length = Some(upload.file_length);
    video.media_key_timestamp = Some(upload.media_key_timestamp);
    video.streaming_sidecar = upload.streaming_sidecar;
    video.mimetype = Some("video/mp4".to_owned());
    video.jpeg_thumbnail = thumbnail;
    video.gif_playback = Some(true);
    video.gif_attribution = Some(wa::message::video_message::Attribution::GIPHY);
    video.caption = caption.filter(|c| !c.is_empty());
    if item.width > 0 && item.height > 0 {
        video.width = Some(item.width);
        video.height = Some(item.height);
    }
    video.context_info = context.map(MessageField::some).unwrap_or_default();
    let mut msg = wa::Message::default();
    msg.video_message = MessageField::some(video);
    msg
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Trimmed real GIPHY trending response (key-free).
    const SAMPLE: &[u8] = include_bytes!("testdata/giphy_trending.json");

    #[test]
    fn parses_a_trending_response() {
        let page = parse_response(SAMPLE).unwrap();
        assert_eq!(page.items.len(), 1);
        let gif = &page.items[0];
        assert_eq!(gif.id, "dlBKeNrvU0UoI24FQo");
        assert_eq!(gif.title, "Robert Downey Jr Ok GIF");
        assert!(gif.preview_url.ends_with("/200w.webp"), "{}", gif.preview_url);
        assert!(gif.still_url.ends_with("/200w_s.gif"), "{}", gif.still_url);
        assert!(gif.mp4_url.ends_with("/giphy.mp4"), "{}", gif.mp4_url);
        assert!(!gif.mp4_url.contains("200w"), "the original rendition, not fixed_width");
        assert_eq!((gif.width, gif.height), (450, 450));
        assert!(gif.preview_w > 0 && gif.preview_h > 0);
        // count 1 of 500 at offset 0.
        assert_eq!(page.next_offset, Some(1));
    }

    #[test]
    fn falls_back_between_renditions_and_skips_unusable_entries() {
        let body = br#"{
          "data": [
            {"id":"a","title":"","images":{
              "fixed_width":{"url":"https://media.giphy.com/a/200w.gif","mp4":"https://media.giphy.com/a/200w.mp4","width":"200","height":"150"},
              "fixed_width_still":{"url":"https://media.giphy.com/a/200w_s.gif","width":"200","height":"150"}}},
            {"id":"b","images":{"fixed_width":{"url":"https://media.giphy.com/b/200w.gif"}}},
            {"title":"no id"}
          ],
          "pagination":{"total_count":3,"count":3,"offset":0}
        }"#;
        let page = parse_response(body).unwrap();
        assert_eq!(page.items.len(), 1);
        let gif = &page.items[0];
        assert_eq!(gif.preview_url, "https://media.giphy.com/a/200w.gif");
        assert_eq!(gif.mp4_url, "https://media.giphy.com/a/200w.mp4");
        assert_eq!((gif.width, gif.height), (200, 150));
        assert_eq!(page.next_offset, None);
        assert!(parse_response(b"{}").is_err());
    }

    #[test]
    fn request_urls_are_encoded() {
        let url = request_url("k&y", &GifQuery::Search(" thumbs up! ".into()), 48);
        assert_eq!(
            url,
            "https://api.giphy.com/v1/gifs/search?q=thumbs%20up%21&api_key=k%26y&limit=24&offset=48&rating=pg-13"
        );
        let trending = request_url("key", &GifQuery::Trending, 0);
        assert!(trending.starts_with("https://api.giphy.com/v1/gifs/trending?api_key=key&limit=24&offset=0"));
    }

    #[test]
    fn only_giphy_hosts_are_fetched() {
        assert!(is_giphy_url("https://media0.giphy.com/media/x/giphy.mp4?cid=1"));
        assert!(!is_giphy_url("http://media.giphy.com/x"));
        assert!(!is_giphy_url("https://evil.com/media.giphy.com/x"));
        assert!(!is_giphy_url("https://giphy.com.evil.com/x"));
    }

    #[test]
    fn gif_video_message_loops_with_attribution() {
        let upload = Uploaded {
            url: "https://u".into(),
            direct_path: "/d".into(),
            media_key: [1; 32],
            file_enc_sha256: [2; 32],
            file_sha256: [3; 32],
            file_length: 143_574,
            media_key_timestamp: 5,
            streaming_sidecar: None,
        };
        let item = GifItem {
            id: "x".into(),
            title: "t".into(),
            preview_url: String::new(),
            preview_w: 200,
            preview_h: 200,
            still_url: String::new(),
            mp4_url: String::new(),
            width: 450,
            height: 400,
        };
        let mut ctx = wa::ContextInfo::default();
        ctx.stanza_id = Some("Q1".into());
        let msg = video_message(upload.clone(), &item, Some(vec![0xff, 0xd8]), Some("Hello".to_owned()), Some(ctx));
        let v = msg.video_message.as_option().unwrap();
        assert_eq!(v.gif_playback, Some(true));
        assert_eq!(v.gif_attribution, Some(wa::message::video_message::Attribution::GIPHY));
        assert_eq!(v.mimetype.as_deref(), Some("video/mp4"));
        assert_eq!((v.width, v.height), (Some(450), Some(400)));
        assert_eq!(v.file_length, Some(143_574));
        assert_eq!(v.jpeg_thumbnail.as_deref(), Some(&[0xff, 0xd8][..]));
        assert_eq!(v.caption.as_deref(), Some("Hello"));
        assert_eq!(v.context_info.as_option().unwrap().stanza_id.as_deref(), Some("Q1"));
        let plain = video_message(upload, &item, None, Some(String::new()), None);
        assert_eq!(plain.video_message.as_option().unwrap().caption, None, "an empty caption is not sent");
    }
}

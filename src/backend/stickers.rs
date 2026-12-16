//! Sticker picker support: the pure pieces (keys, protos, webp metadata, categories, sticker
//! creation) plus the store glue shared by ingest, downloads and actions.
//!
//! A sticker is identified by the lowercase hex of its `file_sha256`; the `stickers` table
//! keeps an encoded `StickerMessage` (no context_info) so it can be re-sent without any
//! re-upload.

use std::path::{Path, PathBuf};

use anyhow::{Context, anyhow, bail};
use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD as B64, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD};
use whatsapp_rust::prelude::{MessageExt, MessageField, ProtoMessage, wa};

use super::{Backend, UiEvent, Uploaded};
use crate::store::Writer;

/// WhatsApp's size limit for a static sticker.
pub const MAX_STICKER_BYTES: usize = 100 * 1024;
/// Stickers are 512 × 512.
pub const STICKER_SIDE: u32 = 512;
const QUALITY_STEPS: [f32; 8] = [80.0, 70.0, 60.0, 50.0, 40.0, 30.0, 20.0, 10.0];

pub fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::with_capacity(bytes.len() * 2), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

/// Where a sticker without a message file is stored.
pub fn sticker_path(key: &str) -> PathBuf {
    crate::paths::media_dir().join("stickers").join(format!("{key}.webp"))
}

/// One sticker ready for the `stickers` table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub key: String,
    /// Encoded `StickerMessage`, context_info stripped.
    pub raw: Vec<u8>,
    pub animated: bool,
    /// Space-separated emoji tags carried by the proto itself (usually empty).
    pub emojis: String,
}

/// `None` without a file hash (nothing identifies the sticker).
pub fn entry_from_sticker(sm: &wa::message::StickerMessage) -> Option<Entry> {
    let sha = sm.file_sha256.as_deref().filter(|s| !s.is_empty())?;
    let mut stripped = sm.clone();
    stripped.context_info = MessageField::default();
    Some(Entry {
        key: hex(sha),
        raw: stripped.encode_to_vec(),
        animated: sm.is_animated == Some(true),
        emojis: sm.emojis.as_deref().map(|e| e.split_whitespace().collect::<Vec<_>>().join(" ")).unwrap_or_default(),
    })
}

/// The phone's encoding of `filehash` varies (padded or not, standard or URL-safe alphabet),
/// so accept every base64 variant of a 32-byte SHA-256.
fn decode_filehash(filehash: &str) -> Option<Vec<u8>> {
    let s = filehash.trim();
    [&B64, &STANDARD_NO_PAD, &URL_SAFE, &URL_SAFE_NO_PAD]
        .into_iter()
        .find_map(|engine| engine.decode(s).ok())
        .filter(|sha| sha.len() == 32)
}

/// Shape of an undecodable filehash for diagnostics (never the value itself).
pub fn describe_filehash(filehash: &str) -> String {
    let has = |f: fn(char) -> bool| filehash.chars().any(f);
    format!(
        "len {}, '+/' {}, '-_' {}, '=' {}, non-base64 {}",
        filehash.len(),
        has(|c| c == '+' || c == '/'),
        has(|c| c == '-' || c == '_'),
        has(|c| c == '='),
        has(|c| !(c.is_ascii_alphanumeric() || "+/-_=".contains(c))),
    )
}

/// Table key of an app-state `filehash` (base64 SHA-256 → lowercase hex).
pub fn key_of_filehash(filehash: &str) -> Option<String> {
    decode_filehash(filehash).map(|sha| hex(&sha))
}

/// App-state timestamps may arrive in milliseconds; the store works in seconds.
pub fn unix_seconds(ts: i64) -> i64 {
    if ts > 100_000_000_000 { ts / 1000 } else { ts }
}

/// A favorite synced from the phone. `filehash` is the base64 SHA-256 of the decrypted file;
/// the action carries everything else needed to download it. `None` when the hash is
/// malformed or the media reference is incomplete.
pub fn entry_from_favorite(filehash: &str, a: &wa::sync_action_value::StickerAction) -> Option<Entry> {
    let sha = decode_filehash(filehash)?;
    let key = a.media_key.as_deref().filter(|k| !k.is_empty())?;
    let path = a.direct_path.as_deref().filter(|p| !p.is_empty())?;
    let mut sm = wa::message::StickerMessage::default();
    sm.file_sha256 = Some(sha);
    sm.media_key = Some(key.to_vec());
    sm.direct_path = Some(path.to_owned());
    sm.url = a.url.clone();
    sm.file_enc_sha256 = a.file_enc_sha256.clone();
    sm.mimetype = Some(a.mimetype.clone().unwrap_or_else(|| "image/webp".to_owned()));
    sm.width = a.width;
    sm.height = a.height;
    sm.file_length = a.file_length;
    sm.is_lottie = a.is_lottie;
    entry_from_sticker(&sm)
}

/// Record the sticker of a stored/ingested message (`base_raw` = encoded `wa::Message`).
/// Not a sticker message → nothing.
pub fn record_message(w: &Writer, base_raw: &[u8], ts: i64) -> anyhow::Result<()> {
    let msg = wa::Message::decode_from_slice(base_raw)?;
    let Some(entry) = msg.get_base_message().sticker_message.as_option().and_then(entry_from_sticker) else {
        return Ok(());
    };
    w.upsert_sticker(&entry.key, &entry.raw, ts, entry.animated)?;
    if !entry.emojis.is_empty() {
        w.set_sticker_emojis(&entry.key, &entry.emojis, false)?;
    }
    Ok(())
}

/// The message to send for a stored sticker: a fresh copy with the optional quote attached.
pub fn outgoing_message(raw: &[u8], context: Option<wa::ContextInfo>) -> anyhow::Result<wa::Message> {
    let mut sm = wa::message::StickerMessage::decode_from_slice(raw).context("corrupt stored sticker")?;
    sm.context_info = context.map(MessageField::some).unwrap_or_default();
    let mut msg = wa::Message::default();
    msg.sticker_message = MessageField::some(sm);
    Ok(msg)
}

/// The sticker message for a freshly uploaded 512 × 512 webp.
pub fn created_message(upload: Uploaded, context: Option<wa::ContextInfo>) -> wa::Message {
    let mut sm = wa::message::StickerMessage::default();
    sm.url = Some(upload.url);
    sm.direct_path = Some(upload.direct_path);
    sm.media_key = Some(upload.media_key.to_vec());
    sm.file_sha256 = Some(upload.file_sha256.to_vec());
    sm.file_enc_sha256 = Some(upload.file_enc_sha256.to_vec());
    sm.file_length = Some(upload.file_length);
    sm.media_key_timestamp = Some(upload.media_key_timestamp);
    sm.mimetype = Some("image/webp".to_owned());
    sm.width = Some(STICKER_SIDE);
    sm.height = Some(STICKER_SIDE);
    sm.is_animated = Some(false);
    sm.context_info = context.map(MessageField::some).unwrap_or_default();
    let mut msg = wa::Message::default();
    msg.sticker_message = MessageField::some(sm);
    msg
}

// ---------------------------------------------------------------------------------------
// WebP metadata
// ---------------------------------------------------------------------------------------

/// What the sticker file itself says.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WebpInfo {
    pub animated: bool,
    /// Emoji tags from the WhatsApp EXIF JSON.
    pub emojis: Vec<String>,
}

/// Walks the RIFF chunks: the VP8X animation flag (or an ANIM chunk) and the `"emojis"`
/// array of the EXIF JSON WhatsApp embeds. No image decoding.
pub fn inspect_webp(bytes: &[u8]) -> WebpInfo {
    let mut info = WebpInfo::default();
    if bytes.len() < 12 || &bytes[..4] != b"RIFF" || &bytes[8..12] != b"WEBP" {
        return info;
    }
    let mut pos = 12;
    while pos + 8 <= bytes.len() {
        let fourcc = &bytes[pos..pos + 4];
        let size = u32::from_le_bytes([bytes[pos + 4], bytes[pos + 5], bytes[pos + 6], bytes[pos + 7]]) as usize;
        let start = pos + 8;
        let end = start.saturating_add(size).min(bytes.len());
        let payload = &bytes[start..end];
        match fourcc {
            b"VP8X" => info.animated |= payload.first().is_some_and(|f| f & 0x02 != 0),
            b"ANIM" => info.animated = true,
            b"EXIF" => info.emojis = emojis_in_exif(payload),
            _ => {}
        }
        pos = start.saturating_add(size + (size & 1));
    }
    info
}

fn emojis_in_exif(payload: &[u8]) -> Vec<String> {
    const KEY: &[u8] = b"\"emojis\"";
    let Some(at) = payload.windows(KEY.len()).position(|w| w == KEY) else { return Vec::new() };
    let tail = String::from_utf8_lossy(&payload[at + KEY.len()..]);
    let Some(open) = tail.find('[') else { return Vec::new() };
    json_strings_until_close(&tail[open + 1..])
}

/// String elements of a JSON array body (after `[`), up to the closing `]`.
fn json_strings_until_close(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        match c {
            ']' => break,
            '"' => {
                let mut cur = String::new();
                let mut pending_high: Option<u32> = None;
                while let Some(c) = chars.next() {
                    match c {
                        '"' => break,
                        '\\' => match chars.next() {
                            Some('u') => {
                                let hex: String = chars.by_ref().take(4).collect();
                                let Ok(unit) = u32::from_str_radix(&hex, 16) else { continue };
                                match (pending_high.take(), unit) {
                                    (Some(high), 0xDC00..=0xDFFF) => {
                                        let cp = 0x10000 + ((high - 0xD800) << 10) + (unit - 0xDC00);
                                        cur.extend(char::from_u32(cp));
                                    }
                                    (_, 0xD800..=0xDBFF) => pending_high = Some(unit),
                                    _ => cur.extend(char::from_u32(unit)),
                                }
                            }
                            Some('n' | 't' | 'r') | None => {}
                            Some(other) => cur.push(other),
                        },
                        other => cur.push(other),
                    }
                }
                let cur = cur.trim();
                if !cur.is_empty() && !cur.contains(char::is_whitespace) {
                    out.push(cur.to_owned());
                }
            }
            _ => {}
        }
    }
    out
}

/// Store the local file of a sticker: path, emoji tags and (when the file disagrees) the
/// animated flag of the stored proto.
pub fn apply_file_info(w: &Writer, key: &str, path: &Path, info: &WebpInfo) -> anyhow::Result<()> {
    w.set_sticker_path(key, &path.to_string_lossy())?;
    if !info.emojis.is_empty() {
        w.set_sticker_emojis(key, &info.emojis.join(" "), true)?;
    }
    if let Some((raw, _)) = w.sticker(key)?
        && let Ok(mut sm) = wa::message::StickerMessage::decode_from_slice(&raw)
        && (sm.is_animated == Some(true)) != info.animated
    {
        sm.is_animated = Some(info.animated);
        w.set_sticker_media(key, &sm.encode_to_vec(), info.animated)?;
    }
    Ok(())
}

/// A sticker file just landed on disk: index it and tell the UI.
pub async fn index_file(b: &Backend, key: &str, path: &Path) -> anyhow::Result<()> {
    let bytes = tokio::fs::read(path).await.with_context(|| format!("Cannot read {}", path.display()))?;
    let info = inspect_webp(&bytes);
    b.store.with(|w| apply_file_info(w, key, path, &info))?;
    b.ui.send(UiEvent::StickersChanged);
    Ok(())
}

// ---------------------------------------------------------------------------------------
// Categories
// ---------------------------------------------------------------------------------------

/// Emotion categories of the picker's top row (after Recent and Favorites).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StickerCategory {
    Love,
    Happy,
    Sad,
    Angry,
    Celebrate,
    Greet,
}

impl StickerCategory {
    pub const ALL: [Self; 6] = [Self::Love, Self::Happy, Self::Sad, Self::Angry, Self::Celebrate, Self::Greet];

    /// Representative emoji for the category icon.
    pub fn icon(self) -> &'static str {
        match self {
            Self::Love => "❤️",
            Self::Happy => "😀",
            Self::Sad => "😢",
            Self::Angry => "😠",
            Self::Celebrate => "🎉",
            Self::Greet => "👋",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Love => "Love",
            Self::Happy => "Happy",
            Self::Sad => "Sad",
            Self::Angry => "Angry",
            Self::Celebrate => "Celebrate",
            Self::Greet => "Greet",
        }
    }
}

const LOVE: &str = "❤💕💖💗💓💞💘💝😍🥰😘😻💋💑😚😗😙🤍🖤💜💙💚💛🧡🤎💟❣💌🫶😽";
const HAPPY: &str = "😀😃😄😁😆😅😂🤣😊🙂🙃😉😎😋😜😝😛🤪😏😌🤗🤩😺😸😹☺😇🤭😄🥲😼";
const SAD: &str = "😢😭🥺🥹😞😔😟😕🙁☹😩😫😿😥😓😰😨😧😦😪💔😖😣😒🤕";
const ANGRY: &str = "😠😡🤬😤👿😾💢👊🖕😈";
const CELEBRATE: &str = "🎉🥳👏🙌🎊🎈🎂🍾🥂🎁🏆🎆🎇✨🥇💃🕺🍻🎶🎵🪩";
const GREET: &str = "👋🙋🤝🤙✌🖐✋🤚🙏👍👌🤟";

fn category_of(c: char) -> Option<StickerCategory> {
    [
        (LOVE, StickerCategory::Love),
        (HAPPY, StickerCategory::Happy),
        (SAD, StickerCategory::Sad),
        (ANGRY, StickerCategory::Angry),
        (CELEBRATE, StickerCategory::Celebrate),
        (GREET, StickerCategory::Greet),
    ]
    .into_iter()
    .find_map(|(set, cat)| set.contains(c).then_some(cat))
}

/// The category of a sticker given its emoji tags: that of the first tagged emoji that maps
/// to one (variation selectors, skin tones and ZWJ joins are transparent).
pub fn sticker_category<S: AsRef<str>>(emojis: &[S]) -> Option<StickerCategory> {
    emojis.iter().flat_map(|e| e.as_ref().chars()).find_map(category_of)
}

// ---------------------------------------------------------------------------------------
// Creating a sticker from an image
// ---------------------------------------------------------------------------------------

/// Decode any supported image (GIF: first frame), fit it into a transparent 512 × 512
/// canvas keeping the aspect ratio, and encode lossy WebP, lowering the quality until the
/// file is at most 100 KB.
pub fn prepare_sticker(bytes: &[u8]) -> anyhow::Result<Vec<u8>> {
    use image::imageops::{FilterType, overlay};

    let img = image::load_from_memory(bytes).context("unsupported or corrupt image")?;
    let fitted = img.resize(STICKER_SIDE, STICKER_SIDE, FilterType::Lanczos3).to_rgba8();
    let mut canvas = image::RgbaImage::new(STICKER_SIDE, STICKER_SIDE);
    let x = (STICKER_SIDE - fitted.width()) / 2;
    let y = (STICKER_SIDE - fitted.height()) / 2;
    overlay(&mut canvas, &fitted, i64::from(x), i64::from(y));

    let encoder = webp::Encoder::from_rgba(canvas.as_raw(), STICKER_SIDE, STICKER_SIDE);
    for quality in QUALITY_STEPS {
        let out = encoder
            .encode_simple(false, quality)
            .map_err(|e| anyhow!("WebP encoding failed: {e:?}"))?;
        if out.len() <= MAX_STICKER_BYTES {
            return Ok(out.to_vec());
        }
    }
    bail!("This image is too detailed to fit WhatsApp's 100 KB sticker limit. Try a simpler image.")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Store;

    fn sticker(sha: u8) -> wa::message::StickerMessage {
        let mut sm = wa::message::StickerMessage::default();
        sm.url = Some("https://mmg.whatsapp.net/x".into());
        sm.file_sha256 = Some(vec![sha; 32]);
        sm.file_enc_sha256 = Some(vec![2; 32]);
        sm.media_key = Some(vec![3; 32]);
        sm.mimetype = Some("image/webp".into());
        sm.height = Some(512);
        sm.width = Some(512);
        sm.direct_path = Some("/v/t62/abc".into());
        sm.file_length = Some(1234);
        sm.is_animated = Some(true);
        sm.png_thumbnail = Some(vec![9, 9]);
        let mut ctx = wa::ContextInfo::default();
        ctx.stanza_id = Some("OLDQUOTE".into());
        sm.context_info = MessageField::some(ctx);
        sm
    }

    fn quote() -> wa::ContextInfo {
        let mut ctx = wa::ContextInfo::default();
        ctx.stanza_id = Some("Q1".into());
        ctx.participant = Some("123@s.whatsapp.net".into());
        ctx
    }

    #[test]
    fn entry_strips_context_and_keys_by_hash() {
        let sm = sticker(0xab);
        let entry = entry_from_sticker(&sm).unwrap();
        assert_eq!(entry.key, "ab".repeat(32));
        assert!(entry.animated);
        let stored = wa::message::StickerMessage::decode_from_slice(&entry.raw).unwrap();
        assert!(!stored.context_info.is_set());
        assert_eq!(stored.media_key, sm.media_key);
        let mut hashless = sm;
        hashless.file_sha256 = None;
        assert!(entry_from_sticker(&hashless).is_none());
    }

    #[test]
    fn outgoing_message_copies_fields_and_quotes() {
        let sm = sticker(7);
        let raw = entry_from_sticker(&sm).unwrap().raw;

        let plain = outgoing_message(&raw, None).unwrap();
        let sent = plain.sticker_message.as_option().unwrap();
        assert_eq!(sent.url, sm.url);
        assert_eq!(sent.file_sha256, sm.file_sha256);
        assert_eq!(sent.file_enc_sha256, sm.file_enc_sha256);
        assert_eq!(sent.media_key, sm.media_key);
        assert_eq!(sent.direct_path, sm.direct_path);
        assert_eq!(sent.file_length, sm.file_length);
        assert_eq!(sent.mimetype, sm.mimetype);
        assert_eq!((sent.width, sent.height), (Some(512), Some(512)));
        assert_eq!(sent.is_animated, Some(true));
        assert!(!sent.context_info.is_set(), "the original quote must not leak");

        let replying = outgoing_message(&raw, Some(quote())).unwrap();
        let ctx = replying.sticker_message.as_option().unwrap().context_info.as_option().unwrap();
        assert_eq!(ctx.stanza_id.as_deref(), Some("Q1"));
        assert_eq!(ctx.participant.as_deref(), Some("123@s.whatsapp.net"));
    }

    #[test]
    fn filehash_accepts_every_base64_variant() {
        // Bytes chosen so the encodings contain '+'/'/' (standard) vs '-'/'_' (URL-safe).
        let sha = [0xFBu8; 32];
        let want = key_of_filehash(&B64.encode(sha));
        assert!(want.is_some());
        for encoded in [STANDARD_NO_PAD.encode(sha), URL_SAFE.encode(sha), URL_SAFE_NO_PAD.encode(sha)] {
            assert_eq!(key_of_filehash(&encoded), want, "{encoded}");
        }
        assert_eq!(key_of_filehash(&B64.encode([1u8; 31])), None, "not a SHA-256");
        assert_eq!(key_of_filehash("not base64!"), None);
    }

    #[test]
    fn favorite_action_becomes_a_sendable_sticker() {
        let hash = B64.encode([5u8; 32]);
        let mut a = wa::sync_action_value::StickerAction::default();
        a.url = Some("https://mmg.whatsapp.net/y".into());
        a.media_key = Some(vec![3; 32]);
        a.file_enc_sha256 = Some(vec![4; 32]);
        a.direct_path = Some("/v/t62/fav".into());
        a.width = Some(512);
        a.height = Some(512);
        a.is_favorite = Some(true);
        let entry = entry_from_favorite(&hash, &a).unwrap();
        assert_eq!(entry.key, "05".repeat(32));
        let msg = outgoing_message(&entry.raw, None).unwrap();
        let sm = msg.sticker_message.as_option().unwrap();
        assert_eq!(sm.file_sha256.as_deref(), Some(&[5u8; 32][..]));
        assert_eq!(sm.mimetype.as_deref(), Some("image/webp"));
        assert_eq!(sm.direct_path.as_deref(), Some("/v/t62/fav"));

        assert!(entry_from_favorite("not base64!", &a).is_none());
        a.media_key = None;
        assert!(entry_from_favorite(&hash, &a).is_none());
    }

    #[test]
    fn upload_becomes_a_sticker_message() {
        let upload = Uploaded {
            url: "https://u".into(),
            direct_path: "/d".into(),
            media_key: [1; 32],
            file_enc_sha256: [2; 32],
            file_sha256: [3; 32],
            file_length: 4096,
            media_key_timestamp: 99,
            streaming_sidecar: None,
        };
        let msg = created_message(upload, Some(quote()));
        let sm = msg.sticker_message.as_option().unwrap();
        assert_eq!(sm.mimetype.as_deref(), Some("image/webp"));
        assert_eq!((sm.width, sm.height), (Some(512), Some(512)));
        assert_eq!(sm.file_length, Some(4096));
        assert_eq!(sm.is_animated, Some(false));
        assert_eq!(sm.context_info.as_option().unwrap().stanza_id.as_deref(), Some("Q1"));
        assert_eq!(entry_from_sticker(sm).unwrap().key, "03".repeat(32));
    }

    fn riff(chunks: &[(&[u8; 4], Vec<u8>)]) -> Vec<u8> {
        let mut body = b"WEBP".to_vec();
        for (id, data) in chunks {
            body.extend_from_slice(*id);
            body.extend_from_slice(&(data.len() as u32).to_le_bytes());
            body.extend_from_slice(data);
            if data.len() % 2 == 1 {
                body.push(0);
            }
        }
        let mut out = b"RIFF".to_vec();
        out.extend_from_slice(&(body.len() as u32).to_le_bytes());
        out.extend(body);
        out
    }

    #[test]
    fn webp_exif_emojis_and_animation_flag() {
        let mut exif = b"II*\0\x08\0\0\0\x01\0\x41\x57\x07\0".to_vec();
        exif.extend_from_slice(
            r#"{"sticker-pack-id":"abc","sticker-pack-name":"Pack","emojis":["\ud83d\ude02","❤️",""]}"#.as_bytes(),
        );
        let file = riff(&[(b"VP8X", vec![0x12, 0, 0, 0, 0, 0, 0, 0, 0, 0]), (b"VP8 ", vec![1, 2, 3]), (b"EXIF", exif)]);
        let info = inspect_webp(&file);
        assert!(info.animated);
        assert_eq!(info.emojis, ["😂", "❤️"]);

        let still = riff(&[(b"VP8X", vec![0x10, 0, 0, 0, 0, 0, 0, 0, 0, 0]), (b"VP8 ", vec![1])]);
        assert_eq!(inspect_webp(&still), WebpInfo::default());
        assert_eq!(inspect_webp(b"garbage"), WebpInfo::default());
    }

    #[test]
    fn file_info_updates_the_row() {
        let path = std::env::temp_dir().join(format!("wa-lite-stickers-{}.db", std::process::id()));
        let store = Store::open(&path).unwrap();
        let entry = entry_from_sticker(&sticker(1)).unwrap();
        store
            .with(|w| {
                w.upsert_sticker(&entry.key, &entry.raw, 10, true)?;
                let info = WebpInfo { animated: false, emojis: vec!["😂".into(), "🤣".into()] };
                apply_file_info(w, &entry.key, Path::new("C:/x/a.webp"), &info)?;
                let (raw, p) = w.sticker(&entry.key)?.unwrap();
                assert_eq!(p.as_deref(), Some("C:/x/a.webp"));
                let sm = wa::message::StickerMessage::decode_from_slice(&raw).unwrap();
                assert_eq!(sm.is_animated, Some(false));
                Ok(())
            })
            .unwrap();
        drop(store);
        for suffix in ["", "-wal", "-shm"] {
            let mut p = path.clone().into_os_string();
            p.push(suffix);
            let _ = std::fs::remove_file(p);
        }
    }

    #[test]
    fn categories_follow_the_first_mapped_emoji() {
        assert_eq!(sticker_category(&["😍"]), Some(StickerCategory::Love));
        assert_eq!(sticker_category(&["❤️"]), Some(StickerCategory::Love));
        assert_eq!(sticker_category(&["🤣", "😢"]), Some(StickerCategory::Happy));
        assert_eq!(sticker_category(&["🌵", "😭"]), Some(StickerCategory::Sad));
        assert_eq!(sticker_category(&["🤬"]), Some(StickerCategory::Angry));
        assert_eq!(sticker_category(&["🥳"]), Some(StickerCategory::Celebrate));
        assert_eq!(sticker_category(&["👋🏽"]), Some(StickerCategory::Greet));
        assert_eq!(sticker_category(&["🌵"]), None);
        assert_eq!(sticker_category::<&str>(&[]), None);
    }

    #[test]
    fn created_sticker_fits_512_and_the_size_cap() {
        // 2000 × 1000 pseudo-random noise: incompressible enough to force quality stepping.
        let mut state = 0x1234_5678_u32;
        let noise = image::RgbaImage::from_fn(2000, 1000, |_, _| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let [a, b, c, _] = state.to_be_bytes();
            image::Rgba([a, b, c, 255])
        });
        let mut png = Vec::new();
        noise.write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png).unwrap();

        let webp = prepare_sticker(&png).unwrap();
        assert!(webp.len() <= MAX_STICKER_BYTES, "{} bytes", webp.len());
        let decoded = image::load_from_memory_with_format(&webp, image::ImageFormat::WebP).unwrap().to_rgba8();
        assert_eq!(decoded.dimensions(), (512, 512));
        // 2000 × 1000 fits as 512 × 256: transparent bars above and below, picture in between.
        assert_eq!(decoded.get_pixel(256, 20)[3], 0);
        assert_eq!(decoded.get_pixel(256, 492)[3], 0);
        assert_eq!(decoded.get_pixel(256, 256)[3], 255);

        assert!(prepare_sticker(b"not an image").is_err());
    }
}

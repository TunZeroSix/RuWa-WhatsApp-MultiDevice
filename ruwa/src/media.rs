//! Fetching, converting and saving pictures, videos, voice notes, stickers and documents.

use crate::{
    app::App,
    error::{ApiError, Result},
    store::now,
};
use base64::Engine;
use bytes::{Bytes, BytesMut};
use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader, Limits, codecs::jpeg::JpegEncoder};
use reqwest::{dns, redirect};
use std::{
    io::Cursor,
    net::{IpAddr, Ipv6Addr},
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

/// A file given by an API caller, before any conversion.
#[derive(Clone, Debug, Default)]
pub struct File {
    pub name: String,
    pub mime: String,
    pub data: Bytes,
}

// ---- fetching addresses given by callers ----

/// Private, local and reserved addresses are off limits: a caller could otherwise use this
/// server to reach machines only it can see.
fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            let [a, b, c, _] = ip.octets();
            !(ip.is_private()
                || ip.is_loopback()
                || ip.is_link_local()
                || ip.is_documentation()
                || ip.is_multicast()
                || a == 0
                || a >= 240
                || (a == 100 && (64..128).contains(&b))
                || (a == 192 && b == 0 && c == 0)
                || (a == 198 && (b == 18 || b == 19)))
        }
        IpAddr::V6(ip) => {
            if let Some(v4) = ip.to_ipv4_mapped() {
                return is_public(v4.into());
            }
            let [a, b, ..] = ip.segments();
            // Only global unicast, minus documentation and the ranges that tunnel to IPv4.
            ip != Ipv6Addr::LOCALHOST && a & 0xe000 == 0x2000 && a != 0x2002 && !(a == 0x2001 && (b == 0 || b == 0xdb8))
        }
    }
}

/// Addresses written as numbers never reach the resolver, so they are checked here.
fn literal_is_public(url: &url::Url) -> bool {
    match url.host() {
        Some(url::Host::Ipv4(ip)) => is_public(ip.into()),
        Some(url::Host::Ipv6(ip)) => is_public(ip.into()),
        Some(url::Host::Domain(_)) => true,
        None => false,
    }
}

struct PublicOnly;

impl dns::Resolve for PublicOnly {
    fn resolve(&self, name: dns::Name) -> dns::Resolving {
        Box::pin(async move {
            let found: Vec<_> = tokio::net::lookup_host((name.as_str(), 0)).await?.filter(|a| is_public(a.ip())).collect();
            if found.is_empty() {
                return Err("refusing to fetch non-public address".into());
            }
            Ok(Box::new(found.into_iter()) as dns::Addrs)
        })
    }
}

pub fn public_client() -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .no_proxy()
        .dns_resolver(std::sync::Arc::new(PublicOnly))
        .redirect(redirect::Policy::custom(|attempt| {
            if attempt.previous().len() >= 10 {
                attempt.error("too many redirects")
            } else if !literal_is_public(attempt.url()) {
                attempt.error("refusing to fetch non-public address")
            } else {
                attempt.follow()
            }
        }))
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(120))
        .user_agent("Mozilla/5.0 (compatible; link preview)")
        .build()?)
}

pub async fn fetch(app: &App, raw: &str, max: u64) -> Result<File> {
    let url = crate::config::validate_http_url(raw)?;
    if !literal_is_public(&url) {
        return Err(ApiError::invalid("refusing to fetch non-public address"));
    }
    download(&app.http_public, url, max).await
}

async fn download(client: &reqwest::Client, url: url::Url, max: u64) -> Result<File> {
    let too_large = || ApiError::invalid(format!("the file behind the URL is larger than {} MB", max / 1_000_000));
    let failed = |e: reqwest::Error| {
        let mut text = e.without_url().to_string();
        text.insert_str(0, "could not download the URL: ");
        ApiError::invalid(text)
    };
    let mut response = client.get(url).send().await.map_err(failed)?.error_for_status().map_err(failed)?;
    if response.content_length().is_some_and(|n| n > max) {
        return Err(too_large());
    }
    let header = |name: &str| response.headers().get(name).and_then(|v| v.to_str().ok()).unwrap_or_default().to_owned();
    let mime = header("content-type").split(';').next().unwrap_or_default().trim().to_ascii_lowercase();
    let name = header("content-disposition")
        .split(';')
        .find_map(|p| p.trim().strip_prefix("filename=").map(|n| n.trim_matches('"').to_owned()))
        .or_else(|| response.url().path_segments()?.next_back().map(str::to_owned))
        .unwrap_or_default();
    let mut data = BytesMut::new();
    while let Some(chunk) = response.chunk().await.map_err(failed)? {
        if (data.len() + chunk.len()) as u64 > max {
            return Err(too_large());
        }
        data.extend_from_slice(&chunk);
    }
    Ok(File { name: safe_name(&name), mime, data: data.freeze() })
}

/// Reads `data:image/png;base64,...` or bare base64, as MCP clients send files.
pub fn from_base64(raw: &str, name: &str) -> Result<File> {
    let (mime, body) = match raw.strip_prefix("data:").and_then(|r| r.split_once(";base64,")) {
        Some((mime, body)) => (mime.to_ascii_lowercase(), body),
        None => (String::new(), raw),
    };
    let clean: String = body.chars().filter(|c| !c.is_ascii_whitespace()).collect();
    let data = base64::engine::general_purpose::STANDARD.decode(clean).map_err(|_| ApiError::invalid("the file is not valid base64"))?;
    Ok(File { name: safe_name(name), mime, data: data.into() })
}

// ---- file types and names ----

/// Recognises a file by its first bytes; the name and declared type can be wrong.
pub fn sniff(data: &[u8]) -> Option<&'static str> {
    let at = |offset: usize, magic: &[u8]| data.get(offset..offset + magic.len()) == Some(magic);
    Some(match () {
        _ if at(0, b"\xff\xd8\xff") => "image/jpeg",
        _ if at(0, b"\x89PNG\r\n\x1a\n") => "image/png",
        _ if at(0, b"GIF8") => "image/gif",
        _ if at(0, b"RIFF") && at(8, b"WEBP") => "image/webp",
        _ if at(0, b"RIFF") && at(8, b"WAVE") => "audio/wav",
        _ if at(0, b"RIFF") && at(8, b"AVI ") => "video/avi",
        _ if at(4, b"ftypM4A") => "audio/mp4",
        _ if at(4, b"ftypqt") => "video/quicktime",
        _ if at(4, b"ftyp") => "video/mp4",
        _ if at(0, b"\x1a\x45\xdf\xa3") => {
            if data[..data.len().min(512)].windows(8).any(|w| w == b"matroska") { "video/x-matroska" } else { "video/webm" }
        }
        _ if at(0, b"OggS") => "audio/ogg",
        _ if at(0, b"fLaC") => "audio/flac",
        _ if at(0, b"#!AMR") => "audio/amr",
        _ if at(0, b"ID3") || at(0, b"\xff\xfb") || at(0, b"\xff\xf3") => "audio/mpeg",
        _ if at(0, b"\xff\xf1") || at(0, b"\xff\xf9") => "audio/aac",
        _ if at(0, b"%PDF-") => "application/pdf",
        _ => return None,
    })
}

pub fn guess_mime(file: &File) -> String {
    let named = mime_guess::from_path(&file.name).first_raw().filter(|m| *m != "application/octet-stream");
    let given = Some(file.mime.as_str()).filter(|m| !m.is_empty() && *m != "application/octet-stream");
    named.or(sniff(&file.data)).or(given).unwrap_or("application/octet-stream").to_owned()
}

pub fn extension(mime: &str) -> &'static str {
    match mime.split(';').next().unwrap_or_default().trim() {
        "image/jpeg" => "jpg",
        "image/png" => "png",
        "image/webp" => "webp",
        "image/gif" => "gif",
        "video/mp4" => "mp4",
        "video/3gpp" => "3gp",
        "audio/ogg" => "ogg",
        "audio/mpeg" => "mp3",
        "audio/mp4" => "m4a",
        "audio/aac" => "aac",
        "application/pdf" => "pdf",
        other => mime_guess::get_mime_extensions_str(other).and_then(|e| e.first().copied()).unwrap_or("bin"),
    }
}

/// Keeps only the last part of a name and drops characters with a meaning in paths or shells.
pub fn safe_name(raw: &str) -> String {
    let last = raw.rsplit(['/', '\\']).next().unwrap_or_default();
    let clean: String = last.chars().map(|c| if c.is_alphanumeric() || " ._-()".contains(c) { c } else { '_' }).collect();
    let clean = clean.trim_matches([' ', '.']);
    let skip = clean.chars().count().saturating_sub(120);
    clean.chars().skip(skip).collect()
}

/// Stores downloaded media and returns its path below the data folder, as webhooks report it.
pub async fn save(app: &App, name: &str, mime: &str, data: &[u8]) -> Result<String> {
    let mut name = safe_name(name);
    if name.is_empty() {
        name = format!("media.{}", extension(mime));
    }
    let file = format!("{}-{}-{name}", now(), uuid::Uuid::new_v4());
    tokio::fs::write(app.cfg.media_dir().join(&file), data).await?;
    Ok(format!("statics/media/{file}"))
}

// ---- pictures ----

fn decode(data: &[u8]) -> Result<DynamicImage> {
    let bad = |e: image::ImageError| ApiError::invalid(format!("the image could not be read: {e}"));
    let mut reader = ImageReader::new(Cursor::new(data)).with_guessed_format()?;
    // A tiny file can claim to be enormous; refuse before memory is reserved for it.
    let mut limits = Limits::default();
    limits.max_image_width = Some(12_000);
    limits.max_image_height = Some(12_000);
    limits.max_alloc = Some(256 * 1024 * 1024);
    reader.limits(limits);
    let mut decoder = reader.into_decoder().map_err(bad)?;
    let orientation = decoder.orientation().map_err(bad)?;
    let mut picture = DynamicImage::from_decoder(decoder).map_err(bad)?;
    picture.apply_orientation(orientation);
    Ok(picture)
}

/// JPEG has no transparency, so see-through parts become white instead of black.
fn jpeg(picture: &DynamicImage, quality: u8) -> Result<Vec<u8>> {
    let rgba = picture.to_rgba8();
    let mut canvas = image::RgbaImage::from_pixel(rgba.width(), rgba.height(), image::Rgba([255; 4]));
    image::imageops::overlay(&mut canvas, &rgba, 0, 0);
    let mut out = Vec::new();
    DynamicImage::ImageRgba8(canvas).to_rgb8().write_with_encoder(JpegEncoder::new_with_quality(&mut out, quality))?;
    Ok(out)
}

/// Scales down to fit the box; smaller pictures stay as they are.
fn fit(picture: &DynamicImage, width: u32, height: u32) -> DynamicImage {
    if picture.width() <= width && picture.height() <= height {
        return picture.clone();
    }
    picture.resize(width, height, image::imageops::FilterType::Lanczos3)
}

pub struct Picture {
    pub data: Vec<u8>,
    pub mime: &'static str,
    pub thumbnail: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

/// `hd` keeps up to 2560 pixels, `compress` 600; otherwise the original bytes are sent.
pub fn prepare_image(data: &[u8], compress: bool, hd: bool) -> Result<Picture> {
    let picture = decode(data)?;
    let thumbnail = jpeg(&fit(&picture, 100, 512), 75)?;
    let mime = sniff(data).unwrap_or_default();
    let (data, mime, picture) = if hd {
        let small = fit(&picture, 2560, 2560);
        (jpeg(&small, 92)?, "image/jpeg", small)
    } else if compress {
        let small = fit(&picture, 600, 2560);
        (jpeg(&small, 80)?, "image/jpeg", small)
    } else if mime == "image/jpeg" || mime == "image/png" {
        (data.to_vec(), mime, picture)
    } else {
        // Phones only show JPEG and PNG as pictures.
        let mut out = Cursor::new(Vec::new());
        picture.write_to(&mut out, ImageFormat::Png)?;
        (out.into_inner(), "image/png", picture)
    };
    Ok(Picture { data, mime, thumbnail, width: picture.width(), height: picture.height() })
}

/// A square JPEG for profile pictures.
pub fn avatar(data: &[u8]) -> Result<Vec<u8>> {
    let picture = decode(data)?;
    let side = picture.width().min(picture.height());
    let square = picture.crop_imm((picture.width() - side) / 2, (picture.height() - side) / 2, side, side);
    jpeg(&fit(&square, 640, 640), 85)
}

// ---- ffmpeg ----

/// A private folder that disappears when the work is done or fails.
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Result<Self> {
        let path = std::env::temp_dir().join(format!("ruwa-{}", uuid::Uuid::new_v4()));
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder.create(&path)?;
        Ok(Self(path))
    }
    fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

async fn run(program: &str, input: &Path, before: &[&str], after: &[&str]) -> Result<Vec<u8>> {
    let mut command = tokio::process::Command::new(program);
    // Playlists could make ffmpeg open other files or addresses; only the given file is allowed.
    command.args(["-v", "error", "-protocol_whitelist", "file,pipe"]).args(before);
    command.arg("-i").arg(input).args(after);
    command.stdin(Stdio::null()).kill_on_drop(true);
    let output = tokio::time::timeout(Duration::from_secs(120), command.output())
        .await
        .map_err(|_| ApiError::internal("converting the file took too long"))?
        .map_err(|_| ApiError::internal(format!("{program} not installed")))?;
    if !output.status.success() {
        let text = String::from_utf8_lossy(&output.stderr);
        return Err(ApiError::invalid(format!("the file could not be converted: {}", text.lines().last().unwrap_or("unknown format"))));
    }
    Ok(output.stdout)
}

const VIDEO_FORMATS: [&str; 2] = ["-format_whitelist", "mov,matroska,webm,avi"];
const AUDIO_FORMATS: [&str; 2] = ["-format_whitelist", "mov,matroska,webm,ogg,mp3,wav,flac,aac,amr,asf"];

async fn seconds(input: &Path, formats: &[&str]) -> u32 {
    let out = run("ffprobe", input, formats, &["-show_entries", "format=duration", "-of", "default=nw=1:nk=1"]).await;
    out.ok().and_then(|o| String::from_utf8_lossy(&o).trim().parse::<f64>().ok()).unwrap_or(0.0) as u32
}

pub struct Video {
    pub data: Vec<u8>,
    pub mime: String,
    pub thumbnail: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub seconds: u32,
}

pub async fn prepare_video(data: &[u8], compress: bool, hd: bool) -> Result<Video> {
    let dir = TempDir::new()?;
    let (input, output) = (dir.path("source"), dir.path("out.mp4"));
    tokio::fs::write(&input, data).await?;
    let scale = "scale=100:512:force_original_aspect_ratio=decrease";
    let frame = run("ffmpeg", &input, &VIDEO_FORMATS, &["-frames:v", "1", "-vf", scale, "-f", "image2pipe", "-c:v", "png", "pipe:1"]).await?;
    let thumbnail = jpeg(&decode(&frame)?, 75)?;
    let mut converted = None;
    if hd || compress {
        let (quality, size) = if hd {
            ("23", "scale='min(1280,iw)':'min(1280,ih)':force_original_aspect_ratio=decrease:force_divisible_by=2")
        } else {
            ("28", "scale=720:-2")
        };
        let target = output.to_string_lossy();
        #[rustfmt::skip]
        let args = ["-c:v", "libx264", "-crf", quality, "-preset", "fast", "-vf", size, "-pix_fmt", "yuv420p",
            "-c:a", "aac", "-b:a", "128k", "-movflags", "+faststart", "-y", &target];
        run("ffmpeg", &input, &VIDEO_FORMATS, &args).await?;
        converted = Some(tokio::fs::read(&output).await?);
    }
    let source = if converted.is_some() { &output } else { &input };
    let size = run("ffprobe", source, &VIDEO_FORMATS, &["-select_streams", "v:0", "-show_entries", "stream=width,height", "-of", "csv=p=0"]).await?;
    let size = String::from_utf8_lossy(&size).into_owned();
    let mut size = size.trim().split(',').map(|n| n.parse().unwrap_or(0));
    let seconds = seconds(source, &VIDEO_FORMATS).await;
    let data = converted.unwrap_or_else(|| data.to_vec());
    Ok(Video {
        mime: sniff(&data).unwrap_or("video/mp4").into(),
        thumbnail,
        width: size.next().unwrap_or(0),
        height: size.next().unwrap_or(0),
        seconds,
        data,
    })
}

pub struct Audio {
    pub data: Vec<u8>,
    pub mime: String,
    pub seconds: u32,
    pub waveform: Option<Vec<u8>>,
}

/// Voice notes must be Opus; WhatsApp draws them with 64 bars.
pub async fn prepare_audio(file: &File, voice_note: bool) -> Result<Audio> {
    let dir = TempDir::new()?;
    let input = dir.path("source");
    tokio::fs::write(&input, &file.data).await?;
    let seconds = seconds(&input, &AUDIO_FORMATS).await;
    let mime = guess_mime(file);
    if !voice_note {
        return Ok(Audio { data: file.data.to_vec(), mime, seconds, waveform: None });
    }
    // 100 loudness samples per second are plenty for 64 bars, whatever the length.
    let pcm = run("ffmpeg", &input, &AUDIO_FORMATS, &["-ac", "1", "-ar", "8000", "-t", "3600", "-f", "s8", "pipe:1"]).await?;
    let data = if sniff(&file.data) == Some("audio/ogg") && file.data[..file.data.len().min(64)].windows(8).any(|w| w == b"OpusHead") {
        file.data.to_vec()
    } else {
        #[rustfmt::skip]
        let args = ["-vn", "-c:a", "libopus", "-b:a", "64k", "-vbr", "on", "-application", "voip", "-ar", "48000", "-ac", "1", "-f", "ogg", "pipe:1"];
        run("ffmpeg", &input, &AUDIO_FORMATS, &args).await?
    };
    Ok(Audio { data, mime: "audio/ogg; codecs=opus".into(), seconds, waveform: Some(waveform(&pcm)) })
}

/// Loudness of 64 equal parts, 0 to 100, with quiet parts lifted a little.
fn waveform(pcm: &[u8]) -> Vec<u8> {
    let size = (pcm.len() / 64).max(1);
    let loudness = |i: usize| {
        let part = pcm.get(i * size..((i + 1) * size).min(pcm.len())).unwrap_or_default();
        let sum: f64 = part.iter().map(|b| f64::from(*b as i8).powi(2)).sum();
        (sum / part.len().max(1) as f64).sqrt()
    };
    let levels: Vec<f64> = (0..64).map(loudness).collect();
    let peak = levels.iter().copied().fold(0.0, f64::max).max(1.0);
    levels.iter().map(|l| ((l / peak).powf(0.7) * 100.0) as u8).collect()
}

pub struct Sticker {
    pub data: Vec<u8>,
    pub animated: bool,
    pub width: u32,
    pub height: u32,
}

/// Canvas size when the file is an animated WebP.
fn animated_webp(data: &[u8]) -> Option<(u32, u32)> {
    let animated = sniff(data) == Some("image/webp") && data.get(12..16) == Some(b"VP8X") && data.get(20)? & 2 != 0;
    let edge = |at: usize| Some(u32::from_le_bytes([*data.get(at)?, *data.get(at + 1)?, *data.get(at + 2)?, 0]) + 1);
    animated.then_some((edge(24)?, edge(27)?))
}

pub async fn prepare_sticker(data: &[u8]) -> Result<Sticker> {
    const MAX_ANIMATED: usize = 1_000_000;
    if let Some((width, height)) = animated_webp(data).filter(|size| *size == (512, 512))
        && data.len() <= MAX_ANIMATED
    {
        return Ok(Sticker { data: data.to_vec(), animated: true, width, height });
    }
    let dir = TempDir::new()?;
    let (input, output) = (dir.path("source"), dir.path("out.webp"));
    let target = output.to_string_lossy().into_owned();
    if sniff(data) == Some("image/gif") {
        // Reading the header first refuses oversized pictures before ffmpeg sees them.
        decode(data)?;
        tokio::fs::write(&input, data).await?;
        let filter = "fps=15,scale=512:512:force_original_aspect_ratio=decrease,format=rgba,pad=512:512:(ow-iw)/2:(oh-ih)/2:color=0x00000000";
        for quality in ["60", "35", "10"] {
            #[rustfmt::skip]
            let args = ["-t", "10", "-vf", filter, "-c:v", "libwebp_anim", "-q:v", quality, "-loop", "0", "-an", "-y", &target];
            run("ffmpeg", &input, &["-format_whitelist", "gif"], &args).await?;
            let made = tokio::fs::read(&output).await?;
            if made.len() <= MAX_ANIMATED {
                let animated = animated_webp(&made).is_some();
                return Ok(Sticker { data: made, animated, width: 512, height: 512 });
            }
        }
        return Err(ApiError::invalid("the animated sticker is too large, use a shorter or simpler GIF"));
    }
    let picture = fit(&decode(data)?, 512, 512);
    let (width, height) = (picture.width(), picture.height());
    let mut png = Cursor::new(Vec::new());
    picture.to_rgba8().write_to(&mut png, ImageFormat::Png)?;
    tokio::fs::write(&input, png.into_inner()).await?;
    let made = run("ffmpeg", &input, &[], &["-c:v", "libwebp", "-q:v", "60", "-an", "-y", &target]).await;
    let data = match made {
        Ok(_) => tokio::fs::read(&output).await?,
        // Without ffmpeg the built-in encoder still works, only the file is bigger.
        Err(_) => {
            let mut out = Cursor::new(Vec::new());
            picture.to_rgba8().write_to(&mut out, ImageFormat::WebP)?;
            out.into_inner()
        }
    };
    Ok(Sticker { data, animated: false, width, height })
}

/// Small preview for documents that are pictures. Other documents show an icon.
pub fn document_thumbnail(mime: &str, data: &[u8]) -> Option<Vec<u8>> {
    if !mime.starts_with("image/") {
        return None;
    }
    jpeg(&fit(&decode(data).ok()?, 100, 512), 75).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png(width: u32, height: u32) -> Vec<u8> {
        let mut out = Cursor::new(Vec::new());
        image::RgbaImage::from_fn(width, height, |x, _| image::Rgba([x as u8, 80, 120, 255])).write_to(&mut out, ImageFormat::Png).unwrap();
        out.into_inner()
    }

    async fn ffmpeg_makes(args: &[&str], name: &str) -> Vec<u8> {
        let dir = TempDir::new().unwrap();
        let out = dir.path(name);
        let status = tokio::process::Command::new("ffmpeg").args(["-v", "error"]).args(args).arg(&out).status().await.unwrap();
        assert!(status.success());
        std::fs::read(out).unwrap()
    }

    #[test]
    fn private_addresses_are_refused() {
        for bad in ["127.0.0.1", "10.1.2.3", "169.254.169.254", "100.64.0.1", "0.0.0.0", "::1", "fd00::1", "fe80::1", "::ffff:127.0.0.1", "2002:7f00:1::"] {
            assert!(!is_public(bad.parse().unwrap()), "{bad}");
        }
        for good in ["1.1.1.1", "2606:4700:4700::1111"] {
            assert!(is_public(good.parse().unwrap()), "{good}");
        }
        // The URL parser turns odd spellings into the same address.
        for odd in ["http://2130706433/", "http://0x7f.1/", "http://[::1]/"] {
            assert!(!literal_is_public(&url::Url::parse(odd).unwrap()), "{odd}");
        }
    }

    #[tokio::test]
    async fn names_resolving_to_this_machine_are_refused() {
        let err = download(&public_client().unwrap(), "http://localhost:9/x".parse().unwrap(), 10).await.unwrap_err();
        assert_eq!(err.status, 400);
    }

    #[test]
    fn names_cannot_leave_the_media_folder() {
        assert_eq!(safe_name("../../etc/passwd"), "passwd");
        assert_eq!(safe_name("..\\x\\Laporan 1.pdf"), "Laporan 1.pdf");
        assert_eq!(safe_name(".."), "");
        assert!(safe_name(&"a".repeat(500)).len() <= 120);
    }

    #[test]
    fn pictures_shrink_but_keep_their_shape() {
        let small = prepare_image(&png(1200, 600), true, false).unwrap();
        assert_eq!((small.width, small.height, small.mime), (600, 300, "image/jpeg"));
        let original = png(300, 300);
        assert_eq!(prepare_image(&original, false, false).unwrap().data, original);
        assert!(prepare_image(b"not a picture", false, false).is_err());
    }

    #[test]
    fn base64_reads_plain_and_data_urls() {
        assert_eq!(from_base64("aGk=", "a.txt").unwrap().data, "hi");
        assert_eq!(from_base64("data:image/png;base64,aGk=", "").unwrap().mime, "image/png");
        assert!(from_base64("***", "").is_err());
    }

    #[tokio::test]
    async fn static_sticker_is_webp_within_512() {
        let sticker = prepare_sticker(&png(1024, 512)).await.unwrap();
        assert_eq!((sticker.width, sticker.height, sticker.animated), (512, 256, false));
        assert_eq!(sniff(&sticker.data), Some("image/webp"));
    }

    #[tokio::test]
    async fn gif_becomes_an_animated_sticker() {
        let gif = ffmpeg_makes(&["-f", "lavfi", "-i", "testsrc=d=1:s=64x48:r=5"], "a.gif").await;
        let sticker = prepare_sticker(&gif).await.unwrap();
        assert!(sticker.animated && animated_webp(&sticker.data) == Some((512, 512)));
    }

    #[tokio::test]
    async fn voice_note_is_opus_with_64_bars() {
        let wav = ffmpeg_makes(&["-f", "lavfi", "-i", "sine=d=2"], "a.wav").await;
        let note = prepare_audio(&File { name: "a.wav".into(), mime: String::new(), data: wav.into() }, true).await.unwrap();
        assert_eq!((sniff(&note.data), note.seconds), (Some("audio/ogg"), 2));
        assert_eq!(note.waveform.unwrap().len(), 64);
    }

    #[tokio::test]
    async fn video_gets_size_length_and_preview() {
        let mp4 = ffmpeg_makes(&["-f", "lavfi", "-i", "testsrc=d=2:s=320x240:r=10", "-pix_fmt", "yuv420p"], "a.mp4").await;
        let video = prepare_video(&mp4, true, false).await.unwrap();
        assert_eq!((video.width, video.height, video.seconds, video.mime.as_str()), (720, 540, 2, "video/mp4"));
        assert_eq!(sniff(&video.thumbnail), Some("image/jpeg"));
    }
}

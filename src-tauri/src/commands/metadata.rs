// Audio save and metadata commands
use futures::StreamExt;
use lofty::config::WriteOptions;
use lofty::picture::{MimeType, Picture, PictureType};
use lofty::prelude::*;
use lofty::probe::Probe;
use lofty::tag::Tag;
use metaflac::Tag as FlacTag;
use mp4ameta::{Img, Tag as Mp4Tag};
// use ratio_metadata::{...}; // Import ratio-metadata functions
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use tauri::{command, AppHandle, Emitter, State};

use crate::db::{self, Database};

/// Edit the basic tags of an existing local library track.
#[derive(serde::Deserialize)]
pub struct EditTrackTags {
    title: String,
    artist: String,
    album: String,
    #[serde(default)]
    fields: std::collections::HashMap<String, String>,
    cover: Option<String>,
    #[serde(default)]
    remove_cover: bool,
}

#[command]
pub async fn edit_track_tags(
    track_id: i64,
    tags: EditTrackTags,
    state: State<'_, Database>,
) -> Result<db::queries::Track, String> {
    let track = {
        let conn = state.conn.lock().map_err(|e| e.to_string())?;
        db::queries::get_track_by_id(&conn, track_id)
            .map_err(|e| e.to_string())?
            .ok_or("Track not found")?
    };
    if track.path.contains("://") || !Path::new(&track.path).is_file() {
        return Err("Only local files with direct filesystem access can be edited".into());
    }
    let clean = |s: &str| s.trim().to_string();
    let title = clean(&tags.title);
    let artist = clean(&tags.artist);
    let album = clean(&tags.album);
    if title.is_empty() || artist.is_empty() || album.is_empty() {
        return Err("Title, artist and album must not be empty".into());
    }
    let hash = crate::scanner::metadata::generate_content_hash(
        Some(&title), Some(&artist), Some(&album), track.duration,
    );
    {
        let conn = state.conn.lock().map_err(|e| e.to_string())?;
        let duplicate: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM tracks WHERE content_hash = ?1 AND id != ?2)",
            rusqlite::params![hash, track_id], |row| row.get(0),
        ).map_err(|e| e.to_string())?;
        if duplicate { return Err("These tags match another track in the library".into()); }
    }
    let path = Path::new(&track.path);
    let cover_changed = tags.remove_cover || tags.cover.is_some();
    write_edited_tags(path, &tags, &title, &artist, &album)?;
    let parsed = crate::scanner::extract_metadata(&track.path)
        .ok_or("Tags were saved, but the file could not be rescanned")?;
    let conn = state.conn.lock().map_err(|e| e.to_string())?;
    let (id, _) = db::queries::insert_or_update_track(&conn, &parsed)
        .map_err(|e| format!("Tags were saved, but the library could not be updated: {e}"))?;
    if id != track_id { return Err("Tags were saved, but the library could not be updated; rescan the library".into()); }
    if cover_changed && parsed.track_cover.is_none() {
        db::queries::update_track_cover_path(&conn, id, None).map_err(|e| e.to_string())?;
    }
    crate::scanner::cover_storage::persist_track_covers(&conn, id, &parsed);
    db::queries::get_track_by_id(&conn, id).map_err(|e| e.to_string())?
        .ok_or_else(|| "Tags were saved, but the track could not be reloaded".into())
}

fn write_edited_tags(path: &Path, tags: &EditTrackTags, title: &str, artist: &str, album: &str) -> Result<(), String> {
    let cover_changed = tags.remove_cover || tags.cover.is_some();
    let mut file = Probe::open(path).map_err(|e| e.to_string())?
        .read().map_err(|e| e.to_string())?;
    if file.primary_tag().is_none() {
        file.insert_tag(Tag::new(file.primary_tag_type()));
    }
    let tag = file.primary_tag_mut().ok_or("Cannot create tag for this format")?;
    tag.set_title(title.to_string());
    tag.set_artist(artist.to_string());
    tag.set_album(album.to_string());
    use lofty::tag::ItemKey;
    let keys = [
        ("AlbumArtist", ItemKey::AlbumArtist), ("Composer", ItemKey::Composer),
        ("Genre", ItemKey::Genre), ("TrackNumber", ItemKey::TrackNumber),
        ("TrackTotal", ItemKey::TrackTotal), ("DiscNumber", ItemKey::DiscNumber),
        ("DiscTotal", ItemKey::DiscTotal), ("Year", ItemKey::Year),
        ("Bpm", ItemKey::Bpm), ("Isrc", ItemKey::Isrc), ("Label", ItemKey::Label),
        ("CatalogNumber", ItemKey::CatalogNumber), ("Comment", ItemKey::Comment),
        ("Lyrics", ItemKey::UnsyncLyrics), ("Language", ItemKey::Language),
        ("CopyrightMessage", ItemKey::CopyrightMessage), ("ContentGroup", ItemKey::ContentGroup),
    ];
    for (name, key) in keys {
        if let Some(value) = tags.fields.get(name) {
            if matches!(name, "TrackNumber" | "TrackTotal" | "DiscNumber" | "DiscTotal" | "Year" | "Bpm")
                && !value.trim().is_empty() && value.trim().parse::<u32>().is_err() {
                return Err(format!("{name} must be a non-negative number"));
            }
            tag.remove_key(key.clone());
            if name == "Lyrics" { tag.remove_key(ItemKey::Lyrics); }
            if !value.trim().is_empty() && !tag.insert_text(key, value.trim().to_string()) {
                return Err(format!("{name} is not supported by this audio format"));
            }
        }
    }
    if cover_changed {
        tag.remove_picture_type(PictureType::CoverFront);
        if let Some(encoded) = &tags.cover {
            use base64::Engine;
            if encoded.len() > 14_000_000 { return Err("Cover image exceeds 10 MB".into()); }
            let bytes = base64::engine::general_purpose::STANDARD.decode(encoded)
                .map_err(|_| "Invalid cover image")?;
            if bytes.len() > 10 * 1024 * 1024 { return Err("Cover image exceeds 10 MB".into()); }
            let mime = if bytes.starts_with(&[0xff, 0xd8, 0xff]) { MimeType::Jpeg }
                else if bytes.starts_with(b"\x89PNG\r\n\x1a\n") { MimeType::Png }
                else { return Err("Cover must be a JPEG or PNG image".into()); };
            tag.push_picture(Picture::unchecked(bytes).pic_type(PictureType::CoverFront).mime_type(mime).into());
        }
    }
    tag.save_to_path(path, WriteOptions::default()).map_err(|e| e.to_string())?;
    Ok(())
}

#[cfg(test)]
mod tag_edit_tests {
    use super::*;

    #[test]
    fn edits_wav_tags_without_erasing_unmodified_fields() {
        let path = std::env::temp_dir().join(format!("audion-tags-{}.wav", uuid::Uuid::new_v4()));
        // One second of silent, mono PCM audio.
        let mut wav = Vec::new();
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36u32 + 16000).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&8000u32.to_le_bytes());
        wav.extend_from_slice(&16000u32.to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&16000u32.to_le_bytes());
        wav.resize(wav.len() + 16000, 0);
        std::fs::write(&path, wav).unwrap();
        let mut fields = std::collections::HashMap::new();
        fields.insert("Genre".into(), "Rock".into());
        let mut tags = EditTrackTags { title: "A".into(), artist: "B".into(), album: "C".into(), fields, cover: None, remove_cover: false };
        write_edited_tags(&path, &tags, "A", "B", "C").unwrap();
        tags.fields.clear();
        write_edited_tags(&path, &tags, "New", "B", "C").unwrap();
        let file = Probe::open(&path).unwrap().read().unwrap();
        let tag = file.primary_tag().unwrap();
        assert_eq!(tag.title().as_deref(), Some("New"));
        assert_eq!(tag.genre().as_deref(), Some("Rock"));
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn edits_available_format_fixtures() {
        let Ok(dir) = std::env::var("AUDION_TAG_FIXTURES") else { return };
        for ext in ["mp3", "flac", "ogg", "opus", "m4a", "wav"] {
            let source = Path::new(&dir).join(format!("01 TempleOS Hymn Risen (Remix).{ext}"));
            let target = std::env::temp_dir().join(format!("audion-{}.{}", uuid::Uuid::new_v4(), ext));
            std::fs::copy(source, &target).unwrap();
            let tags = EditTrackTags { title: "Test".into(), artist: "Artist".into(), album: "Album".into(), fields: Default::default(), cover: None, remove_cover: false };
            write_edited_tags(&target, &tags, "Test", "Artist", "Album").unwrap();
            let file = Probe::open(&target).unwrap().read().unwrap();
            assert_eq!(file.primary_tag().unwrap().title().as_deref(), Some("Test"), "{ext}");
            std::fs::remove_file(target).unwrap();
        }
    }
}

#[derive(serde::Deserialize)]
pub struct DownloadAudioInput {
    pub url: String,
    pub path: String,
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub track_number: Option<i32>,
    pub disc_number: Option<i32>,
    pub duration: Option<i32>,
    pub cover_url: Option<String>,
    pub headers: Option<std::collections::HashMap<String, String>>,
}

#[derive(Clone, serde::Serialize)]
struct DownloadProgress {
    path: String,
    current: u64,
    total: u64,
}

#[command]
pub async fn download_and_save_audio(
    app: AppHandle,
    input: DownloadAudioInput,
    state: State<'_, Database>,
) -> Result<String, String> {
    let path = std::path::Path::new(&input.path);

    // Security: Validate path to prevent directory traversal
    // We expect the path to be absolute or at least not escaping its intended parent
    if let Some(parent) = path.parent() {
        // For simplicity, we'll ensure the path doesn't contain traversal components
        // and that it's a subpath of its own parent (which should be the download dir)
        crate::utils::resolve_path(
            parent,
            path.file_name().unwrap_or_default().to_str().unwrap_or(""),
        )
        .map_err(|e| format!("Security Error: {}", e))?;
    } else {
        return Err("Invalid path: No parent directory".to_string());
    }

    // Debug: Log input values
    println!("[Metadata] Saving to path: {}", &input.path);

    // Ensure parent directory exists
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("Failed to create directory: {}", e))?;
    }

    // Download the audio file from URL with progress
    println!("[Metadata] Downloading audio from URL...");
    download_file_with_progress(&app, &input.url, &input.path, input.headers.as_ref()).await?;

    // Probe the actual file type
    let actual_file_type = Probe::open(path)
        .ok()
        .and_then(|p| p.guess_file_type().ok())
        .and_then(|p| p.file_type());

    println!("[Metadata] Detected file type: {:?}", actual_file_type);

    // Always correct the file extension to match the detected type
    let final_path = match actual_file_type {
        Some(ft) => {
            let corrected = correct_extension(path, ft);
            if corrected != path {
                println!(
                    "[Metadata] Correcting extension: .{} -> .{}",
                    path.extension().and_then(|e| e.to_str()).unwrap_or(""),
                    corrected.extension().and_then(|e| e.to_str()).unwrap_or("")
                );
                fs::rename(path, &corrected)
                    .map_err(|e| format!("Failed to rename file to correct extension: {}", e))?;
                // Emit progress event after rename so frontend can match on the correct filename
                let _ = app.emit(
                    "download://progress",
                    DownloadProgress {
                        path: corrected.to_string_lossy().to_string(),
                        current: 0,
                        total: 0,
                    },
                );
            }
            corrected
        }
        None => {
            eprintln!(
                "[Metadata] Warning: Could not detect file type, skipping extension correction"
            );
            path.to_path_buf()
        }
    };

    // Normalize path
    let final_path_str = final_path
        .canonicalize()
        .unwrap_or(final_path.clone())
        .to_string_lossy()
        .to_string()
        .replace(r"\\?\", ""); // Remove Windows extended-length prefix

    // Try to write metadata (non-fatal if it fails)
    // Write metadata based on the file extension, since detection might be unreliable
    let final_ext = final_path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();

    // Consolidate cover art retrieval
    let mut cover_data: Option<Vec<u8>> = None;

    // 1. Try to get local cover file path from DB if possible
    // Note: Reusing the logic that was present in write_metadata_to_file
    // Using track_number as track_id seems to be the intended behavior in the existing code
    if let Some(track_id) = input.track_number.map(|n| n as i64) {
        let conn = state.conn.lock().unwrap();
        if let Ok(Some(local_path)) = db::queries::get_track_cover_path(&conn, track_id) {
            if let Ok(data) = std::fs::read(&local_path) {
                println!("[Metadata] Found local cover art at {}", local_path);
                cover_data = Some(data);
            }
        }
    }

    // 2. If not found locally, try to download with retry
    if cover_data.is_none() {
        if let Some(cover_url) = &input.cover_url {
            if !cover_url.is_empty() {
                println!("[Metadata] Downloading cover art from {}", cover_url);
                cover_data = download_cover_with_retry(cover_url).await;
            }
        }
    }

    match final_ext.as_str() {
        "m4a" | "mp4" | "alac" => match write_m4a_metadata(&final_path, &input, cover_data).await {
            Ok(()) => println!("[Metadata] Successfully wrote M4A metadata"),
            Err(e) => eprintln!("[Metadata] Warning: Could not write M4A metadata: {}", e),
        },
        "mp3" | "ogg" | "opus" | "wav" | "aiff" | "aac" => {
            // For other formats handled by lofty
            match write_metadata_to_file(&final_path, &input, cover_data).await {
                Ok(()) => println!("[Metadata] Successfully wrote metadata to file"),
                Err(e) => eprintln!("[Metadata] Warning: Could not write metadata: {}", e),
            }
        }
        "flac" => {
            match write_flac_metadata(&final_path, &input, cover_data) {
                Ok(()) => println!("[Metadata] Successfully wrote FLAC metadata using metaflac"),
                Err(e) => eprintln!("[Metadata] Failed to write FLAC metadata: {}", e),
            }
            return Ok(final_path_str);
        }
        _ => {
            println!(
                "[Metadata] Unknown file extension '{}', skipping metadata write",
                final_ext
            );
        }
    }

    Ok(final_path_str)
}

/// Rename a file's extension to match its actual detected container type.
/// Returns the original path unchanged if the extension is already correct
/// or if the file type has no known preferred extension.
fn correct_extension(path: &Path, file_type: lofty::file::FileType) -> PathBuf {
    let correct_ext = match file_type {
        lofty::file::FileType::Flac => "flac",
        lofty::file::FileType::Mpeg => "mp3",
        lofty::file::FileType::Aac => "aac",
        lofty::file::FileType::Mp4 => "m4a",
        lofty::file::FileType::Vorbis => "ogg",
        lofty::file::FileType::Opus => "opus",
        lofty::file::FileType::Wav => "wav",
        lofty::file::FileType::Aiff => "aiff",
        lofty::file::FileType::Ape => "ape",
        lofty::file::FileType::Speex => "spx",
        _ => return path.to_path_buf(),
    };

    let current_ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();

    if current_ext == correct_ext {
        path.to_path_buf()
    } else {
        path.with_extension(correct_ext)
    }
}

async fn download_file_with_progress(
    app: &AppHandle,
    url: &str,
    file_path: &str,
    headers: Option<&std::collections::HashMap<String, String>>,
) -> Result<(), String> {
    let mut client_builder = reqwest::Client::builder();
    if let Some(hdrs) = headers {
        let mut header_map = reqwest::header::HeaderMap::new();
        for (k, v) in hdrs {
            if let (Ok(name), Ok(val)) = (
                reqwest::header::HeaderName::from_bytes(k.as_bytes()),
                reqwest::header::HeaderValue::from_str(v),
            ) {
                header_map.insert(name, val);
            }
        }
        client_builder = client_builder.default_headers(header_map);
    }
    let client = client_builder
        .build()
        .map_err(|e| format!("Failed to build HTTP client: {}", e))?;

    let response = client
        .get(url)
        .send()
        .await
        .map_err(|e| format!("Failed to download audio: {}", e))?;

    if !response.status().is_success() {
        return Err(format!(
            "Download failed with status: {}",
            response.status()
        ));
    }

    let total_size = response.content_length().unwrap_or(0);
    let mut file =
        fs::File::create(file_path).map_err(|e| format!("Failed to create file: {}", e))?;
    let mut stream = response.bytes_stream();
    let mut downloaded: u64 = 0;

    while let Some(item) = stream.next().await {
        let chunk = item.map_err(|e| format!("Error while downloading: {}", e))?;
        file.write_all(&chunk)
            .map_err(|e| format!("Error while writing to file: {}", e))?;

        downloaded += chunk.len() as u64;

        // Emit progress event
        let _ = app.emit(
            "download://progress",
            DownloadProgress {
                path: file_path.to_string(),
                current: downloaded,
                total: total_size,
            },
        );
    }

    Ok(())
}

#[command]
pub async fn update_track_after_download(
    state: State<'_, Database>,
    track_id: i64,
    local_path: String,
) -> Result<(), String> {
    let conn = state.conn.lock().unwrap();
    db::queries::update_track_after_download(&conn, track_id, &local_path)
        .map_err(|e| format!("Failed to update track after download: {}", e))
}

/// remove all covers that were auto-fetched online
/// (see db::tracks::clear_fetched_cover_urls)
/// returns the ids of the tracks that were cleared so the frontend can purge its caches
#[command]
pub async fn clear_fetched_covers(state: State<'_, Database>) -> Result<Vec<i64>, String> {
    let conn = state.conn.lock().unwrap();
    let ids = db::queries::clear_fetched_cover_urls(&conn)
        .map_err(|e| format!("Failed to clear fetched covers: {}", e))?;

    // same as update_track_cover_url: keep sync in step so a stale cover isn't restored
    for id in &ids {
        if let Ok(Some(track)) = db::queries::get_track_by_id(&conn, *id) {
            let _ = db::queries::enqueue_track_sync_change(&conn, &track, "update");
        }
    }

    Ok(ids)
}

#[command]
pub async fn update_track_cover_url(
    app: tauri::AppHandle,
    state: State<'_, Database>,
    track_id: i64,
    cover_url: Option<String>,
) -> Result<(), String> {
    let conn = state.conn.lock().unwrap();
    db::queries::update_track_cover_url(&conn, track_id, cover_url.as_deref())
        .map_err(|e| format!("Failed to update cover URL: {}", e))?;

    // Enqueue sync change
    if let Ok(Some(track)) = db::queries::get_track_by_id(&conn, track_id) {
        let _ = db::queries::enqueue_track_sync_change(&conn, &track, "update");
    }

    if let Some(ref url) = cover_url {
        if !url.is_empty() && url.starts_with("http") {
            crate::commands::covers::spawn_track_cover_cache(app, state.inner().clone(), track_id, url.clone());
        }
    }

    Ok(())
}

#[command]
pub async fn update_track_duration(
    state: State<'_, Database>,
    track_id: i64,
    duration: i64,
) -> Result<(), String> {
    let conn = state.conn.lock().unwrap();
    db::queries::update_track_duration(&conn, track_id, duration)
        .map_err(|e| format!("Failed to update track duration: {}", e))?;

    // Enqueue sync change
    if let Ok(Some(track)) = db::queries::get_track_by_id(&conn, track_id) {
        let _ = db::queries::enqueue_track_sync_change(&conn, &track, "update");
    }

    Ok(())
}

#[command]
pub async fn update_local_src(
    state: State<'_, Database>,
    track_id: i64,
    local_src: Option<String>,
) -> Result<(), String> {
    let conn = state.conn.lock().unwrap();
    db::queries::update_local_src(&conn, track_id, local_src.as_deref())
        .map_err(|e| format!("Failed to update local_src: {}", e))
}

async fn write_metadata_to_file(
    path: &Path,
    input: &DownloadAudioInput,
    cover_data: Option<Vec<u8>>,
) -> Result<(), String> {
    // Read the file for metadata with better error handling
    let mut tagged_file = match Probe::open(path) {
        Ok(probe) => match probe.guess_file_type() {
            Ok(probe_with_type) => match probe_with_type.read() {
                Ok(file) => file,
                Err(e) => {
                    eprintln!(
                        "[Metadata] Failed to read file tags: {}. Skipping metadata write.",
                        e
                    );
                    return Ok(()); // Don't fail, just skip
                }
            },
            Err(e) => {
                eprintln!(
                    "[Metadata] Failed to guess file type: {}. Skipping metadata write.",
                    e
                );
                return Ok(());
            }
        },
        Err(e) => {
            eprintln!(
                "[Metadata] Failed to open file for metadata: {}. Skipping metadata write.",
                e
            );
            return Ok(());
        }
    };

    // Get or create primary tag
    let tag = match tagged_file.primary_tag_mut() {
        Some(tag) => tag,
        None => {
            let tag_type = tagged_file.primary_tag_type();
            tagged_file.insert_tag(Tag::new(tag_type));
            match tagged_file.primary_tag_mut() {
                Some(tag) => tag,
                None => {
                    eprintln!("[Metadata] Failed to create tag. Skipping metadata write.");
                    return Ok(());
                }
            }
        }
    };

    // Helper function to sanitize strings
    fn sanitize_string(s: &str) -> String {
        s.chars()
            .filter(|c| {
                c.is_ascii()
                    || c.is_alphanumeric()
                    || c.is_whitespace()
                    || matches!(
                        c,
                        '.' | '-'
                            | '_'
                            | '('
                            | ')'
                            | '['
                            | ']'
                            | ':'
                            | ';'
                            | ','
                            | '!'
                            | '?'
                            | '\''
                            | '"'
                    )
            })
            .collect::<String>()
            .trim()
            .to_string()
    }

    // Set metadata with validation
    if let Some(title) = &input.title {
        let clean_title = sanitize_string(title);
        if !clean_title.is_empty() && clean_title.len() <= 255 {
            tag.set_title(clean_title);
        }
    }
    if let Some(artist) = &input.artist {
        let clean_artist = sanitize_string(artist);
        if !clean_artist.is_empty() && clean_artist.len() <= 255 {
            tag.set_artist(clean_artist);
        }
    }
    if let Some(album) = &input.album {
        let clean_album = sanitize_string(album);
        if !clean_album.is_empty() && clean_album.len() <= 255 {
            tag.set_album(clean_album);
        }
    }
    if let Some(track_num) = input.track_number {
        if track_num > 0 && track_num <= 255 {
            tag.set_track(track_num as u32);
        }
    }
    if let Some(disc_num) = input.disc_number {
        if disc_num > 0 && disc_num <= 255 {
            tag.set_disk(disc_num as u32);
        }
    }

    // If we have cover data, embed it
    if let Some(cover_data) = cover_data {
        if cover_data.len() > 0 && cover_data.len() <= 10 * 1024 * 1024 {
            let mime_type = if cover_data.starts_with(&[0xFF, 0xD8, 0xFF]) {
                Some(MimeType::Jpeg)
            } else if cover_data.starts_with(b"\x89PNG\r\n\x1a\n") {
                Some(MimeType::Png)
            } else if cover_data.starts_with(b"GIF87a") || cover_data.starts_with(b"GIF89a") {
                Some(MimeType::Gif)
            } else {
                None
            };
            if let Some(mime) = mime_type {
                let picture =
                    Picture::unchecked(cover_data)
                        .pic_type(PictureType::CoverFront)
                        .mime_type(mime)
                        .into();
                tag.push_picture(picture);
                println!("[Metadata] Added cover art to file");
            } else {
                eprintln!("[Metadata] Unsupported image format for cover art");
            }
        } else {
            eprintln!(
                "[Metadata] Cover art data size invalid: {} bytes",
                cover_data.len()
            );
        }
    }

    // Save the metadata with error handling
    match tag.save_to_path(path, WriteOptions::default()) {
        Ok(_) => {
            println!("[Metadata] Successfully saved metadata");
            Ok(())
        }
        Err(e) => {
            eprintln!(
                "[Metadata] Failed to save metadata: {}. File may be read-only or corrupted.",
                e
            );
            Ok(()) // Don't fail the download
        }
    }
}

pub async fn download_cover(url: &str) -> Result<Vec<u8>, String> {
    // Validate URL
    if url.is_empty() || !url.starts_with("http") {
        return Err("Invalid cover URL".to_string());
    }

    // Create client with timeout
    let client = reqwest::Client::builder()
        .http1_only()
        .timeout(std::time::Duration::from_secs(45))
        .build()
        .map_err(|e| format!("Failed to create HTTP client: {}", e))?;

    let response = match client
        .get(url)
        .header("User-Agent", "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36")
        .header("Accept", "image/avif,image/webp,image/apng,image/svg+xml,image/*,*/*;q=0.8")
        .send()
        .await {
        Ok(resp) => resp,
        Err(e) => {
            eprintln!("[Metadata] Reqwest error (debug): {:#?}", e);
            return Err(format!("Failed to fetch cover: {}", e));
        }
    };

    if !response.status().is_success() {
        return Err(format!("HTTP error: {}", response.status()));
    }

    // Check content length header
    if let Some(len) = response.content_length() {
        if len == 0 {
            return Err("Empty cover image".to_string());
        }
        if len > 10 * 1024 * 1024 {
            // 10MB limit
            return Err(format!("Cover image too large: {} bytes", len));
        }
    }

    let bytes = response
        .bytes()
        .await
        .map_err(|e| format!("Failed to read cover data: {}", e))?;

    let data = bytes.to_vec();

    // Final size check
    if data.is_empty() {
        return Err("Empty cover data received".to_string());
    }
    if data.len() > 10 * 1024 * 1024 {
        return Err(format!("Cover data too large: {} bytes", data.len()));
    }

    // Basic validation - check if it looks like an image
    if data.len() < 4 {
        return Err("Cover data too small to be a valid image".to_string());
    }

    // Check magic bytes for common image formats
    let is_valid_image = data.starts_with(&[0xFF, 0xD8, 0xFF]) || // JPEG
                        data.starts_with(b"\x89PNG\r\n\x1a\n") || // PNG
                        data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a") || // GIF
                        data.starts_with(b"RIFF") && data.len() >= 12 && &data[8..12] == b"WEBP" || // WebP
                        data.starts_with(&[0x42, 0x4D]); // BMP

    if !is_valid_image {
        return Err("Cover data does not appear to be a valid image".to_string());
    }

    Ok(data)
}

async fn download_cover_with_retry(url: &str) -> Option<Vec<u8>> {
    let mut attempts = 0;
    let max_attempts = 3;
    let mut backoff = 1;

    loop {
        attempts += 1;
        match download_cover(url).await {
            Ok(data) => return Some(data),
            Err(e) => {
                eprintln!(
                    "[Metadata] Failed to download cover (attempt {}/{}): {}",
                    attempts, max_attempts, e
                );
                if attempts >= max_attempts {
                    eprintln!(
                        "[Metadata] Giving up on cover download after {} attempts",
                        max_attempts
                    );
                    return None;
                }
                tokio::time::sleep(tokio::time::Duration::from_secs(backoff)).await;
                backoff *= 2;
            }
        }
    }
}

/// Read metadata from an audio file gracefully
pub fn read_metadata_gracefully(path: &Path) -> Option<lofty::tag::Tag> {
    match Probe::open(path) {
        Ok(probe) => match probe.guess_file_type() {
            Ok(probe_with_type) => match probe_with_type.read() {
                Ok(tagged_file) => {
                    if let Some(tag) = tagged_file.primary_tag() {
                        Some(tag.clone())
                    } else {
                        // Try to get any tag
                        tagged_file.tags().get(0).cloned()
                    }
                }
                Err(e) => {
                    eprintln!(
                        "[Metadata] Failed to read metadata from {}: {}",
                        path.display(),
                        e
                    );
                    None
                }
            },
            Err(e) => {
                eprintln!(
                    "[Metadata] Failed to guess file type for {}: {}",
                    path.display(),
                    e
                );
                None
            }
        },
        Err(e) => {
            eprintln!(
                "[Metadata] Failed to open file for metadata reading {}: {}",
                path.display(),
                e
            );
            None
        }
    }
}

/// Extract basic metadata fields from a tag
pub fn extract_metadata_fields(
    tag: &lofty::tag::Tag,
) -> (Option<String>, Option<String>, Option<String>, Option<u32>) {
    let title = tag.title().map(|s| s.to_string());
    let artist = tag.artist().map(|s| s.to_string());
    let album = tag.album().map(|s| s.to_string());
    let track_number = tag.track();

    (title, artist, album, track_number)
}

async fn write_m4a_metadata(
    path: &Path,
    input: &DownloadAudioInput,
    cover_data: Option<Vec<u8>>,
) -> Result<(), String> {
    // Read the M4A file with better error handling
    let mut tag = match Mp4Tag::read_from_path(path) {
        Ok(tag) => tag,
        Err(e) => {
            eprintln!("[Metadata] Failed to read M4A container: {}. File may not be a valid M4A/MP4 or may be corrupted. Skipping metadata write.", e);
            return Ok(());
        }
    };

    // Helper function to sanitize strings
    fn sanitize_string(s: &str) -> String {
        s.chars()
            .filter(|c| {
                c.is_ascii()
                    || c.is_alphanumeric()
                    || c.is_whitespace()
                    || matches!(
                        c,
                        '.' | '-'
                            | '_'
                            | '('
                            | ')'
                            | '['
                            | ']'
                            | ':'
                            | ';'
                            | ','
                            | '!'
                            | '?'
                            | '\''
                            | '"'
                    )
            })
            .collect::<String>()
            .trim()
            .to_string()
    }

    // Set metadata with validation
    if let Some(title) = &input.title {
        let clean_title = sanitize_string(title);
        if !clean_title.is_empty() && clean_title.len() <= 255 {
            tag.set_title(clean_title);
        }
    }
    if let Some(artist) = &input.artist {
        let clean_artist = sanitize_string(artist);
        if !clean_artist.is_empty() && clean_artist.len() <= 255 {
            tag.set_artist(clean_artist);
        }
    }
    if let Some(album) = &input.album {
        let clean_album = sanitize_string(album);
        if !clean_album.is_empty() && clean_album.len() <= 255 {
            tag.set_album(clean_album);
        }
    }
    if let Some(track_num) = input.track_number {
        if track_num > 0 && (track_num as u32) <= u16::MAX as u32 {
            tag.set_track_number(track_num as u16);
        }
    }
    if let Some(disc_num) = input.disc_number {
        if disc_num > 0 && (disc_num as u32) <= u16::MAX as u32 {
            tag.set_disc_number(disc_num as u16);
        }
    }

    // Download and set cover art if URL provided
    if let Some(cover_data) = cover_data {
        if cover_data.len() > 0 && cover_data.len() <= 10 * 1024 * 1024 {
            // 10MB limit
            // Detect image format by magic bytes
            let img = if cover_data.starts_with(&[0xFF, 0xD8, 0xFF]) {
                Img::jpeg(cover_data)
            } else if cover_data.starts_with(b"\x89PNG\r\n\x1a\n") {
                Img::png(cover_data)
            } else if cover_data.starts_with(b"GIF87a") || cover_data.starts_with(b"GIF89a") {
                // GIF not supported by mp4ameta, use JPEG
                eprintln!("[Metadata] GIF cover art not supported for M4A, converting to JPEG");
                Img::jpeg(cover_data)
            } else if cover_data.starts_with(b"RIFF")
                && cover_data.len() >= 12
                && &cover_data[8..12] == b"WEBP"
            {
                // WebP not supported, use JPEG
                eprintln!("[Metadata] WebP cover art not supported for M4A, converting to JPEG");
                Img::jpeg(cover_data)
            } else {
                eprintln!("[Metadata] Unknown image format for M4A cover art, defaulting to JPEG");
                Img::jpeg(cover_data)
            };
            tag.set_artwork(img);
            println!("[Metadata] Added cover art to M4A file");
        } else {
            eprintln!(
                "[Metadata] Cover art data size invalid: {} bytes",
                cover_data.len()
            );
        }
    }

    // Save the metadata with error handling
    match tag.write_to_path(path) {
        Ok(_) => {
            println!("[Metadata] Successfully saved M4A metadata");
            Ok(())
        }
        Err(e) => {
            eprintln!(
                "[Metadata] Failed to save M4A metadata: {}. File may be read-only or corrupted.",
                e
            );
            Ok(()) // Don't fail the download
        }
    }
}

/// Write FLAC metadata using metaflac
fn write_flac_metadata(
    path: &Path,
    input: &DownloadAudioInput,
    cover_data: Option<Vec<u8>>,
) -> Result<(), String> {
    let mut tag =
        FlacTag::read_from_path(path).map_err(|e| format!("Failed to read FLAC tag: {}", e))?;
    if let Some(title) = &input.title {
        tag.set_vorbis("TITLE", vec![title.clone()]);
    }
    if let Some(artist) = &input.artist {
        tag.set_vorbis("ARTIST", vec![artist.clone()]);
    }
    if let Some(album) = &input.album {
        tag.set_vorbis("ALBUM", vec![album.clone()]);
    }
    if let Some(track_num) = input.track_number {
        tag.set_vorbis("TRACKNUMBER", vec![track_num.to_string()]);
    }
    if let Some(disc_num) = input.disc_number {
        tag.set_vorbis("DISCNUMBER", vec![disc_num.to_string()]);
    }
    // Add cover art if available
    if let Some(cover_data) = cover_data {
        if !cover_data.is_empty() && cover_data.len() <= 10 * 1024 * 1024 {
            let mime_type = if cover_data.starts_with(&[0xFF, 0xD8, 0xFF]) {
                "image/jpeg"
            } else if cover_data.starts_with(b"\x89PNG\r\n\x1a\n") {
                "image/png"
            } else if cover_data.starts_with(b"GIF87a") || cover_data.starts_with(b"GIF89a") {
                "image/gif"
            } else {
                "application/octet-stream"
            };
            tag.add_picture(
                mime_type,
                metaflac::block::PictureType::CoverFront,
                cover_data,
            );
            println!("[Metadata] Added cover art to FLAC file");
        }
    }
    tag.write_to_path(path)
        .map_err(|e| format!("Failed to write FLAC tag: {}", e))?;
    Ok(())
}

use std::{collections::HashMap, path::Path, process::Stdio, time::Duration};

use reqwest::{Body, header};
use serde::Deserialize;
use serde_json::json;
use sqlx::types::Json as DbJson;
use tokio::{fs, process::Command, time};
use tokio_util::io::ReaderStream;
use uuid::Uuid;

use crate::{App, BoxError, Clip};

const MEDIA_FORMATS: &str = "mov,mp4,m4a,3gp,3g2,mj2,matroska,webm,mp3,wav,flac,ogg,aac";

#[derive(sqlx::FromRow)]
struct Job {
    id: Uuid,
    status: String,
    clips: DbJson<Vec<Clip>>,
}

#[derive(Deserialize)]
struct Probe {
    streams: Vec<Stream>,
    format: Format,
}

#[derive(Deserialize)]
struct Stream {
    codec_type: String,
    disposition: Option<Disposition>,
}

#[derive(Deserialize)]
struct Disposition {
    attached_pic: u8,
}

#[derive(Deserialize)]
struct Format {
    duration: Option<String>,
}

#[derive(Deserialize)]
struct DeepgramResponse {
    results: DeepgramResults,
}

#[derive(Deserialize)]
struct DeepgramResults {
    channels: Vec<Channel>,
    #[serde(default)]
    utterances: Option<Vec<Utterance>>,
}

#[derive(Deserialize)]
struct Channel {
    alternatives: Vec<Alternative>,
}

#[derive(Deserialize)]
struct Alternative {
    words: Vec<Word>,
}

#[derive(Deserialize)]
struct Utterance {
    end: f64,
}

#[derive(Deserialize)]
struct Word {
    start: f64,
    end: f64,
    word: String,
    punctuated_word: Option<String>,
}

impl Word {
    fn text(&self) -> &str {
        self.punctuated_word.as_deref().unwrap_or(&self.word)
    }
}

pub async fn run(app: App) {
    loop {
        match claim(&app).await {
            Ok(Some(job)) => finish(&app, job).await,
            Ok(None) => {
                tokio::select! {
                    _ = app.wake.notified() => {}
                    _ = time::sleep(Duration::from_secs(5)) => {}
                }
            }
            Err(error) => {
                eprintln!("Reading the job queue failed: {error}");
                time::sleep(Duration::from_secs(5)).await;
            }
        }
    }
}

async fn claim(app: &App) -> Result<Option<Job>, sqlx::Error> {
    let connected = app.chatgpt.connected().await;
    sqlx::query_as(
        "UPDATE media SET status = CASE WHEN status = 'queued' THEN 'transcribing' ELSE 'translating' END, error = NULL
         WHERE id = (
             SELECT id FROM media
             WHERE status IN ('queued', 'translation_queued') OR ($1 AND status = 'needs_translation')
             ORDER BY created_at, id LIMIT 1 FOR UPDATE SKIP LOCKED
         )
         RETURNING id, status, clips",
    ).bind(connected).fetch_optional(&app.db).await
}

async fn finish(app: &App, job: Job) {
    let id = job.id;
    let (result, failure_status) = if job.status == "transcribing" {
        (transcribe(app, id).await, "failed")
    } else if app.chatgpt.connected().await {
        (translate(app, id, job.clips.0).await, "translation_failed")
    } else {
        (
            set_status(app, id, "needs_translation", None).await,
            "translation_failed",
        )
    };
    if let Err(error) = result {
        eprintln!("Processing {id} failed: {error}");
        let message = error.to_string();
        loop {
            match set_status(app, id, failure_status, Some(&message)).await {
                Ok(()) => break,
                Err(error) => {
                    eprintln!("Saving job status failed: {error}");
                    time::sleep(Duration::from_secs(5)).await;
                }
            }
        }
    }
}

async fn set_status(
    app: &App,
    id: Uuid,
    status: &str,
    error: Option<&str>,
) -> Result<(), BoxError> {
    sqlx::query("UPDATE media SET status = $1, error = $2 WHERE id = $3")
        .bind(status)
        .bind(error)
        .bind(id)
        .execute(&app.db)
        .await?;
    Ok(())
}

async fn transcribe(app: &App, id: Uuid) -> Result<(), BoxError> {
    let key = app
        .deepgram_key
        .as_deref()
        .ok_or("Set DEEPGRAM_API_KEY and restart Oído.")?;
    let directory = app.data.join("media").join(id.to_string());
    let (path, kind) = prepare_playback(&directory).await?;
    let duration = probe(&path)
        .await?
        .format
        .duration
        .and_then(|duration| duration.parse::<f64>().ok())
        .filter(|duration| duration.is_finite() && *duration > 0.0)
        .ok_or("Could not read the duration of this file.")?;
    let duration_ms = (duration * 1000.0).round() as i64;
    sqlx::query("UPDATE media SET kind = $1, duration_ms = $2 WHERE id = $3")
        .bind(kind)
        .bind(duration_ms)
        .bind(id)
        .execute(&app.db)
        .await?;

    let audio = directory.join("speech.flac");
    let result = async {
        let mut ffmpeg = ffmpeg(&path);
        ffmpeg
            .args(["-map", "0:a:0", "-ac", "1", "-ar", "16000", "-c:a", "flac"])
            .arg(&audio);
        convert(&mut ffmpeg).await?;
        recognize(app, key, &audio, duration).await
    }
    .await;
    let _ = fs::remove_file(audio).await;
    let clips = result?;
    sqlx::query(
        "UPDATE media SET clips = $1, status = 'needs_translation', error = NULL WHERE id = $2",
    )
    .bind(DbJson(clips))
    .bind(id)
    .execute(&app.db)
    .await?;
    Ok(())
}

async fn prepare_playback(
    directory: &Path,
) -> Result<(std::path::PathBuf, &'static str), BoxError> {
    let source = directory.join("source");
    let video = directory.join("playback.mp4");
    let audio = directory.join("playback.mp3");
    if fs::try_exists(&video).await? {
        let _ = fs::remove_file(&source).await;
        return Ok((video, "video"));
    }
    if fs::try_exists(&audio).await? {
        let _ = fs::remove_file(&source).await;
        return Ok((audio, "audio"));
    }

    let media = probe(&source).await?;
    if !media
        .streams
        .iter()
        .any(|stream| stream.codec_type == "audio")
    {
        return Err("This file has no audio track.".into());
    }
    let has_video = media.streams.iter().any(|stream| {
        stream.codec_type == "video"
            && stream
                .disposition
                .as_ref()
                .is_none_or(|d| d.attached_pic == 0)
    });

    let mut ffmpeg = ffmpeg(&source);
    ffmpeg.args([
        "-map",
        "0:a:0",
        "-map_metadata",
        "-1",
        "-map_chapters",
        "-1",
    ]);
    let (temporary, destination, kind) = if has_video {
        ffmpeg.args([
            "-map",
            "0:V:0",
            "-c:v",
            "libx264",
            "-preset",
            "veryfast",
            "-crf",
            "23",
            "-vf",
            "scale=trunc(iw/2)*2:trunc(ih/2)*2",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-b:a",
            "128k",
            "-movflags",
            "+faststart",
        ]);
        (directory.join("prepared.mp4"), video, "video")
    } else {
        ffmpeg.args(["-c:a", "libmp3lame", "-q:a", "3", "-ac", "2"]);
        (directory.join("prepared.mp3"), audio, "audio")
    };

    ffmpeg.arg(&temporary);
    if let Err(error) = convert(&mut ffmpeg).await {
        let _ = fs::remove_file(&temporary).await;
        return Err(error);
    }
    fs::rename(temporary, &destination).await?;
    let _ = fs::remove_file(source).await;
    Ok((destination, kind))
}

fn ffmpeg(path: &Path) -> Command {
    let mut command = Command::new("ffmpeg");
    command
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .args([
            "-nostdin",
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-protocol_whitelist",
            "file",
            "-format_whitelist",
            MEDIA_FORMATS,
            "-i",
        ])
        .arg(path);
    command
}

async fn convert(command: &mut Command) -> Result<(), BoxError> {
    let status = time::timeout(Duration::from_secs(1800), command.status())
        .await
        .map_err(|_| "Preparing the file took too long.")?
        .map_err(|_| "FFmpeg is unavailable on the Oído server.")?;
    if !status.success() {
        return Err(
            "FFmpeg could not process this file. Try an MP3, WAV, MP4, or WebM file.".into(),
        );
    }
    Ok(())
}

async fn probe(path: &Path) -> Result<Probe, BoxError> {
    let mut command = Command::new("ffprobe");
    command
        .kill_on_drop(true)
        .stderr(Stdio::null())
        .args([
            "-v",
            "error",
            "-protocol_whitelist",
            "file",
            "-format_whitelist",
            MEDIA_FORMATS,
            "-show_entries",
            "stream=codec_type:stream_disposition=attached_pic:format=duration",
            "-of",
            "json",
        ])
        .arg(path);
    let output = time::timeout(Duration::from_secs(60), command.output())
        .await
        .map_err(|_| "Reading media information took too long.")?
        .map_err(|_| "FFprobe is unavailable on the Oído server.")?;
    if !output.status.success() {
        return Err("Could not read this file. Try an MP3, WAV, MP4, or WebM file.".into());
    }
    Ok(serde_json::from_slice(&output.stdout)?)
}

async fn recognize(
    app: &App,
    key: &str,
    audio: &Path,
    duration: f64,
) -> Result<Vec<Clip>, BoxError> {
    let file = fs::File::open(audio).await?;
    let length = file.metadata().await?.len();
    let response = app
        .client
        .post("https://api.deepgram.com/v1/listen")
        .query(&[
            ("model", "nova-3"),
            ("language", "es"),
            ("smart_format", "true"),
            ("utterances", "true"),
        ])
        .header(header::AUTHORIZATION, format!("Token {key}"))
        .header(header::CONTENT_LENGTH, length)
        .header(header::CONTENT_TYPE, "audio/flac")
        .timeout(Duration::from_secs(720))
        .body(Body::wrap_stream(ReaderStream::new(file)))
        .send()
        .await
        .map_err(|_| "Could not reach Deepgram or the transcription timed out.")?;
    match response.status().as_u16() {
        200 => {}
        401 | 403 => {
            return Err(
                "Deepgram rejected the API key. Check DEEPGRAM_API_KEY and restart Oído.".into(),
            );
        }
        429 => return Err("Deepgram is rate limiting requests. Try again in a moment.".into()),
        status => return Err(format!("Deepgram returned HTTP {status}.").into()),
    }
    let response = response
        .json::<DeepgramResponse>()
        .await
        .map_err(|_| "Could not read Deepgram’s transcript.")?;
    let words = response
        .results
        .channels
        .into_iter()
        .next()
        .and_then(|channel| channel.alternatives.into_iter().next())
        .map(|alternative| alternative.words)
        .unwrap_or_default();
    let clips = make_clips(
        &words,
        response.results.utterances.as_deref().unwrap_or_default(),
        duration,
    );
    if clips.is_empty() {
        return Err("Deepgram did not find any speech in this file.".into());
    }
    Ok(clips)
}

fn make_clips(words: &[Word], utterances: &[Utterance], duration: f64) -> Vec<Clip> {
    let words: Vec<_> = words
        .iter()
        .filter(|word| {
            word.start >= 0.0
                && word.end > word.start
                && word.start < duration
                && !word.text().trim().is_empty()
        })
        .collect();
    let mut clips = Vec::new();
    let mut first = 0;
    while first < words.len() {
        let start = words[first].start;
        let last_index = words.len() - 1;
        let mut last = first;
        if words[last_index].end - start <= 38.0 {
            last = last_index;
        } else {
            let mut best_score = f64::INFINITY;
            for index in first..last_index {
                let elapsed = words[index].end - start;
                if elapsed > 39.0 {
                    break;
                }
                // End sooner when the recording contains a long gap in speech.
                let gap = words[index + 1].start - words[index].end;
                if gap >= 8.0 {
                    last = index;
                    break;
                }
                if elapsed < 19.0 {
                    last = index;
                    continue;
                }
                let sentence = words[index]
                    .text()
                    .trim_end_matches(['"', '”', '»', ')'])
                    .ends_with(['.', '?', '!', '…']);
                let utterance = utterances
                    .binary_search_by(|value| value.end.total_cmp(&words[index].end))
                    .is_ok();
                let boundary_bonus = f64::from(sentence) * 5.0
                    + f64::from(utterance) * 2.0
                    + gap.clamp(0.0, 2.0) * 2.0;
                let score = (elapsed - 30.0).abs() - boundary_bonus;
                if score < best_score {
                    best_score = score;
                    last = index;
                }
            }
        }

        let headroom = if first == 0 {
            start
        } else {
            (start - words[first - 1].end) / 2.0
        };
        let end = words[last].end.min(duration);
        let tailroom = if last == last_index {
            duration - end
        } else {
            (words[last + 1].start - end) / 2.0
        };
        let start_ms = ((start - headroom.clamp(0.0, 0.18)) * 1000.0).round() as u64;
        let end_ms = ((end + tailroom.clamp(0.0, 0.18)) * 1000.0).round() as u64;
        clips.push(Clip {
            start_ms,
            end_ms: end_ms.max(start_ms + 1),
            spanish: words[first..=last]
                .iter()
                .map(|word| word.text())
                .collect::<Vec<_>>()
                .join(" "),
            english: None,
        });
        first = last + 1;
    }
    clips
}

async fn translate(app: &App, id: Uuid, mut clips: Vec<Clip>) -> Result<(), BoxError> {
    let (account, model) = app.chatgpt.translation_access(&app.client).await?;
    let pending: Vec<_> = clips
        .iter()
        .enumerate()
        .filter_map(|(index, clip)| clip.english.is_none().then_some(index))
        .collect();
    for batch in pending.chunks(8) {
        let first = batch[0];
        let last = batch[batch.len() - 1];
        let input = json!({
            "before": first.checked_sub(1).map(|index| &clips[index].spanish),
            "clips": batch.iter().map(|index| json!({ "id": index, "spanish": clips[*index].spanish })).collect::<Vec<_>>(),
            "after": clips.get(last + 1).map(|clip| &clip.spanish),
        });
        let text = app
            .chatgpt
            .translate(&app.client, &account, &model, input)
            .await?;
        let translations = parse_translations(&text, batch)?;
        for (index, english) in translations {
            clips[index].english = Some(english);
        }
        sqlx::query("UPDATE media SET clips = $1 WHERE id = $2")
            .bind(DbJson(&clips))
            .bind(id)
            .execute(&app.db)
            .await?;
    }
    set_status(app, id, "ready", None).await
}

pub async fn translate_selection(
    app: &App,
    before: &str,
    selected: &str,
    after: &str,
) -> Result<String, BoxError> {
    let (account, model) = app.chatgpt.translation_access(&app.client).await?;
    let input = json!({
        "before": before,
        "clips": [{ "id": 0, "spanish": selected }],
        "after": after,
    });
    let output = app
        .chatgpt
        .translate(&app.client, &account, &model, input)
        .await?;
    let mut translations = parse_translations(&output, &[0])?;
    Ok(translations
        .remove(&0)
        .expect("validated selection translation"))
}

fn parse_translations(text: &str, batch: &[usize]) -> Result<HashMap<usize, String>, BoxError> {
    #[derive(Deserialize)]
    struct Translation {
        id: usize,
        english: String,
    }

    #[derive(Deserialize)]
    struct Output {
        translations: Vec<Translation>,
    }

    let text = text.trim();
    let text = text
        .strip_prefix("```json")
        .and_then(|text| text.strip_suffix("```"))
        .unwrap_or(text)
        .trim();
    let output: Output = serde_json::from_str(text)
        .map_err(|_| "ChatGPT returned an unreadable translation. Try again.")?;
    let mut translations = HashMap::new();
    for translation in output.translations {
        let english = translation.english.trim();
        if !batch.contains(&translation.id)
            || english.is_empty()
            || translations
                .insert(translation.id, english.into())
                .is_some()
        {
            return Err("ChatGPT returned mismatched clips. Try translation again.".into());
        }
    }
    if translations.len() != batch.len() {
        return Err("ChatGPT returned an incomplete translation. Try again.".into());
    }
    Ok(translations)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uses_a_sentence_boundary_without_losing_words() {
        let words: Vec<_> = (0..65)
            .map(|index| Word {
                start: f64::from(index),
                end: f64::from(index) + 0.65,
                word: format!("palabra{index}"),
                punctuated_word: (index == 27).then(|| "palabra27.".into()),
            })
            .collect();
        let clips = make_clips(&words, &[], 65.0);
        assert!(clips[0].spanish.ends_with("palabra27."));
        assert_eq!(
            clips
                .iter()
                .map(|clip| clip.spanish.split_whitespace().count())
                .sum::<usize>(),
            words.len()
        );
        assert!(
            clips
                .windows(2)
                .all(|pair| pair[0].end_ms <= pair[1].start_ms)
        );
    }

    #[test]
    fn translation_is_matched_by_id() {
        let output =
            r#"{"translations":[{"id":4,"english":"Later."},{"id":2,"english":"Hello."}]}"#;
        let translations = parse_translations(output, &[2, 4]).unwrap();
        assert_eq!(translations[&2], "Hello.");
        assert!(parse_translations(output, &[2, 3]).is_err());
    }
}

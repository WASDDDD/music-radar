//! The AVFoundation audio probe (formerly `AudioProbe.swift`), through objc2: `AVAudioFile`
//! first (whole-file decode, tail decode, duration), then `AVURLAsset` + `AVAssetReader` for
//! anything `AVAudioFile` cannot open, exactly like the Swift code it replaces.

use std::path::Path;

use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2_av_foundation::{
    AVAsset, AVAssetReader, AVAssetReaderStatus, AVAssetReaderTrackOutput, AVAssetTrack,
    AVMediaTypeAudio, AVURLAsset,
};
use objc2_avf_audio::{
    AVAudioFile, AVAudioPCMBuffer, AVFormatIDKey, AVLinearPCMBitDepthKey, AVLinearPCMIsFloatKey,
    AVLinearPCMIsNonInterleaved,
};
use objc2_core_media::{CMTime, CMTimeGetSeconds, CMTimeRange};
use objc2_foundation::{NSDictionary, NSNumber, NSString, NSURL};

use super::ProbeOutcome;

/// `kAudioFormatLinearPCM` ('lpcm') — the CoreAudio four-character code.
const LINEAR_PCM: u32 = 0x6c70_636d;

fn codec_for(path: &str) -> &'static str {
    let ext = Path::new(path)
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "m4a" | "aac" | "mp4" => "aac",
        "flac" => "flac",
        _ => "mp3",
    }
}

/// `AudioProbe.probe(url)`: the probe of one audio file.
pub fn probe(path: &str) -> Option<ProbeOutcome> {
    // AVFoundation sniffs the container by the file extension; the cache files are
    // `<token>.audio`, so probe a symlink carrying the extension the header implies.
    let mut header = [0u8; 12];
    {
        use std::io::Read;
        if let Ok(mut f) = std::fs::File::open(path) {
            let mut got = 0;
            while got < header.len() {
                match f.read(&mut header[got..]) {
                    Ok(0) => break,
                    Ok(n) => got += n,
                    Err(_) => break,
                }
            }
        }
    }
    let ext = super::file_extension(&header);
    let probe_path: String = {
        let current = Path::new(path)
            .extension()
            .map(|e| e.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default();
        if current == ext {
            path.to_string()
        } else {
            let alt = format!("{path}.{ext}");
            let _ = std::fs::remove_file(&alt);
            match std::os::unix::fs::symlink(path, &alt) {
                Ok(()) => alt,
                Err(_) => path.to_string(),
            }
        }
    };
    let ns_path = NSString::from_str(&probe_path);
    let url = NSURL::fileURLWithPath(&ns_path);

    if let Some(r) = audio_file_decode(&url, &probe_path) {
        return Some(r);
    }

    // AVURLAsset route.
    let mut r = ProbeOutcome {
        duration: 0.0,
        codec: codec_for(&probe_path).to_string(),
        has_audio: false,
        full_decoded: false,
        tail_decoded: false,
    };
    #[allow(deprecated)]
    {
        let asset = unsafe { AVURLAsset::URLAssetWithURL_options(&url, None) };
        let av_asset: &AVAsset = &asset;
        let seconds = unsafe { CMTimeGetSeconds(av_asset.duration()) };
        r.duration = if seconds.is_finite() && seconds > 0.0 {
            seconds
        } else {
            0.0
        };
        let tracks = unsafe { av_asset.tracksWithMediaType(AVMediaTypeAudio.unwrap()) };
        let Some(track) = tracks.iter().next() else {
            return Some(r);
        };
        r.has_audio = true;
        r.full_decoded = decode(av_asset, track, None);
        if r.duration > 0.0 {
            let start = (r.duration - 8.0).max(0.0);
            let range = unsafe {
                CMTimeRange {
                    start: CMTime::new((start * 600.0).round() as i64, 600),
                    duration: CMTime::new((5.0 * 600.0).round() as i64, 600),
                }
            };
            r.tail_decoded = decode(av_asset, track, Some(range));
        }
    }
    Some(r)
}

/// `audioFileDecode`: AVAudioFile reading (the format `AVAudioFile` opens: MP3/AAC/FLAC/WAV).
fn audio_file_decode(url: &NSURL, probe_path: &str) -> Option<ProbeOutcome> {
    let file = unsafe { AVAudioFile::initForReading_error(AVAudioFile::alloc(), url) }.ok()?;
    let fmt = unsafe { file.processingFormat() };
    let sample_rate = unsafe { fmt.sampleRate() };
    let total = unsafe { file.length() };
    if !(sample_rate > 0.0) || total <= 0 {
        return None;
    }
    let buffer = unsafe {
        AVAudioPCMBuffer::initWithPCMFormat_frameCapacity(AVAudioPCMBuffer::alloc(), &fmt, 65536)
    }?;
    let mut frames: i64 = 0;
    loop {
        if unsafe { file.readIntoBuffer_error(&buffer) }.is_err() {
            return None;
        }
        let got = unsafe { buffer.frameLength() };
        if got == 0 {
            break;
        }
        frames += i64::from(got);
    }
    let full = frames > 0;
    let tail_start = ((total as f64) - sample_rate * 8.0).max(0.0) as i64;
    unsafe { file.setFramePosition(tail_start) };
    let tail = unsafe { file.readIntoBuffer_error(&buffer) }.is_ok()
        && unsafe { buffer.frameLength() } > 0;
    let duration = total as f64 / sample_rate;
    Some(ProbeOutcome {
        duration,
        codec: codec_for(probe_path).to_string(),
        has_audio: true,
        full_decoded: full,
        tail_decoded: tail,
    })
}

/// `decode(asset, track, settings, range)`: an AVAssetReader pass over the audio track with
/// 16-bit linear PCM output; true when at least one sample buffer was produced and the reader
/// completed (the whole pass, or the 5 s tail range).
fn decode(asset: &AVAsset, track: &AVAssetTrack, range: Option<CMTimeRange>) -> bool {
    let Ok(reader) = (unsafe { AVAssetReader::assetReaderWithAsset_error(asset) }) else {
        return false;
    };
    if let Some(range) = range {
        unsafe { reader.setTimeRange(range) };
    }
    let format_id = NSNumber::new_u32(LINEAR_PCM);
    let depth = NSNumber::new_i32(16);
    let is_float = NSNumber::new_bool(false);
    let non_interleaved = NSNumber::new_bool(false);
    let keys: [&NSString; 4] = unsafe {
        [
            AVFormatIDKey.unwrap(),
            AVLinearPCMBitDepthKey.unwrap(),
            AVLinearPCMIsFloatKey.unwrap(),
            AVLinearPCMIsNonInterleaved.unwrap(),
        ]
    };
    let objects: [Retained<AnyObject>; 4] = unsafe {
        [
            Retained::<AnyObject>::cast(format_id),
            Retained::<AnyObject>::cast(depth),
            Retained::<AnyObject>::cast(is_float),
            Retained::<AnyObject>::cast(non_interleaved),
        ]
    };
    let settings = NSDictionary::from_retained_objects(&keys, &objects);
    let output = unsafe {
        AVAssetReaderTrackOutput::assetReaderTrackOutputWithTrack_outputSettings(
            track,
            Some(&settings),
        )
    };
    unsafe { output.setAlwaysCopiesSampleData(false) };
    if !unsafe { reader.canAddOutput(&output) } {
        return false;
    }
    unsafe { reader.addOutput(&output) };
    if !unsafe { reader.startReading() } {
        return false;
    }
    let mut count: u32 = 0;
    while unsafe { reader.status() } == AVAssetReaderStatus::Reading {
        let Some(_sample) = (unsafe { output.copyNextSampleBuffer() }) else {
            break;
        };
        count += 1;
        if count > 2_000_000 {
            break;
        }
    }
    count > 0 && unsafe { reader.status() } == AVAssetReaderStatus::Completed
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use std::io::Write;

    /// Writes a 12 s 8 kHz 16-bit mono silent WAV and probes it through AVFoundation.
    #[test]
    fn probes_a_wav_file() {
        let path =
            std::env::temp_dir().join(format!("mradar-probe-test-{}.wav", std::process::id()));
        let rate: u32 = 8000;
        let seconds: u32 = 12;
        let samples = rate * seconds;
        let data_len = samples * 2;
        let mut f = std::fs::File::create(&path).expect("create wav");
        f.write_all(b"RIFF").unwrap();
        f.write_all(&(36 + data_len).to_le_bytes()).unwrap();
        f.write_all(b"WAVEfmt ").unwrap();
        f.write_all(&16u32.to_le_bytes()).unwrap();
        f.write_all(&1u16.to_le_bytes()).unwrap(); // PCM
        f.write_all(&1u16.to_le_bytes()).unwrap(); // mono
        f.write_all(&rate.to_le_bytes()).unwrap();
        f.write_all(&(rate * 2).to_le_bytes()).unwrap(); // byte rate
        f.write_all(&2u16.to_le_bytes()).unwrap(); // block align
        f.write_all(&16u16.to_le_bytes()).unwrap(); // bits
        f.write_all(b"data").unwrap();
        f.write_all(&data_len.to_le_bytes()).unwrap();
        f.write_all(&vec![0u8; data_len as usize]).unwrap();
        drop(f);
        let out = super::probe(path.to_str().unwrap()).expect("probe");
        assert!(out.has_audio, "{out:?}");
        assert!(out.full_decoded, "{out:?}");
        assert!(out.tail_decoded, "{out:?}");
        assert!(
            (out.duration - 12.0).abs() < 0.05,
            "duration {}",
            out.duration
        );
        let _ = std::fs::remove_file(&path);
    }
}

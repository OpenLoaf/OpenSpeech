// 继续录制：把新录的一段接到原录音后面，仍是一个普通的单流 OGG 文件。
//
// 不用「两个文件直接首尾相连」（chained OGG）：系统播放器和 webview 多半只认第一段。
// 两段由同一套编码参数产生时，直接搬运已编码的数据包，不解码、不损失音质，一小时的
// 录音也只是一次文件拷贝；参数不同（升级过编码库）才退回解码重编码。
//
// 接缝处两段的数据包会互相重叠出几十毫秒，录音因此比两段之和略长，字幕误差在
// 0.1 秒以内。

use std::fs::File;
use std::io::{BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};

use ogg::{Packet, PacketReader, PacketWriteEndInfo, PacketWriter};

use super::writers::OggEncoder;

/// 没有任何数据包在该页结束时的占位值。
const NO_POSITION: u64 = u64::MAX;

/// 续录期间新音频写在哪：`<id>.cont.ogg`。
pub(super) fn continuation_path(base: &Path) -> PathBuf {
    base.with_extension("cont.ogg")
}

fn joined_path(base: &Path) -> PathBuf {
    base.with_extension("join.ogg")
}

/// 把续录的一段并进 `base`。没有续录文件时什么都不做。
///
/// 任何一步被打断都能重来：先写临时文件；写完整后才删续录文件，此后临时文件就是
/// 完整结果，只差改名。
pub(super) fn absorb_continuation(base: &Path) -> Result<bool, String> {
    let extra = continuation_path(base);
    let joined = joined_path(base);
    let io = |what: &str, e: std::io::Error| format!("{what} {}: {e}", base.display());
    if extra.exists() {
        join(base, &extra, &joined)?;
        std::fs::remove_file(&extra).map_err(|e| io("remove continuation of", e))?;
    } else if !joined.exists() {
        return Ok(false);
    }
    std::fs::rename(&joined, base).map_err(|e| io("replace", e))?;
    log::info!("[meetings] continuation joined into {}", base.display());
    Ok(true)
}

/// 找出某个日期目录里被中断的续录，返回原录音的路径。原录音已删除的残片顺手清掉。
pub(super) fn interrupted_in(day_dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(day_dir) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for path in entries.flatten().map(|e| e.path()) {
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Some(stem) = name
            .strip_suffix(".cont.ogg")
            .or_else(|| name.strip_suffix(".join.ogg"))
        else {
            continue;
        };
        let base = day_dir.join(format!("{stem}.ogg"));
        if base.is_file() {
            found.push(base);
        } else {
            let _ = std::fs::remove_file(&path);
        }
    }
    found.sort();
    found.dedup();
    found
}

/// 录音时长。异常退出的文件没有正常结尾，按最后一个完整的页算。
pub(super) fn duration_ms(path: &Path) -> Result<u64, String> {
    let mut source = Source::open(path)?;
    let mut samples = 0;
    while let Some(packet) = next_packet(&mut source.reader) {
        if packet.absgp_page() != NO_POSITION {
            samples = packet.absgp_page();
        }
    }
    Ok(samples * 1000 / u64::from(source.sample_rate))
}

struct Source {
    reader: PacketReader<BufReader<File>>,
    /// Vorbis 流开头固定三个头：标识、注释、码本。
    headers: [Packet; 3],
    sample_rate: u32,
}

impl Source {
    fn open(path: &Path) -> Result<Self, String> {
        let file = File::open(path).map_err(|e| format!("open {}: {e}", path.display()))?;
        let mut reader = PacketReader::new(BufReader::new(file));
        let mut header = || {
            reader
                .read_packet_expected()
                .map_err(|e| format!("read header of {}: {e}", path.display()))
        };
        let headers = [header()?, header()?, header()?];
        let id = &headers[0].data;
        if id.len() < 16 || &id[..7] != b"\x01vorbis" {
            return Err(format!("{} is not an OGG Vorbis file", path.display()));
        }
        let sample_rate = u32::from_le_bytes([id[12], id[13], id[14], id[15]]);
        if sample_rate == 0 {
            return Err(format!("{} has no sample rate", path.display()));
        }
        Ok(Self {
            reader,
            headers,
            sample_rate,
        })
    }

    fn same_encoding(&self, other: &Source) -> bool {
        self.headers[0].data == other.headers[0].data
            && self.headers[2].data == other.headers[2].data
    }
}

/// 读到损坏处就当结束：断电 / 强退留下的半页不该让前面的录音作废。
fn next_packet(reader: &mut PacketReader<BufReader<File>>) -> Option<Packet> {
    reader.read_packet().ok().flatten()
}

fn join(base: &Path, extra: &Path, out: &Path) -> Result<(), String> {
    let a = Source::open(base)?;
    let Ok(b) = Source::open(extra) else {
        // 刚开始续录就被强退，新文件连头都没写全：保留原录音即可。
        log::warn!("[meetings] continuation {} is unusable", extra.display());
        return std::fs::copy(base, out)
            .map(|_| ())
            .map_err(|e| format!("copy {}: {e}", base.display()));
    };
    let file = File::create(out).map_err(|e| format!("create {}: {e}", out.display()))?;
    let file = if a.same_encoding(&b) {
        copy_packets(a, b, BufWriter::new(file))?
    } else {
        log::warn!("[meetings] encoding differs, re-encoding the whole recording");
        reencode(&[base, extra], BufWriter::new(file))?
    };
    // 接下来就要删掉唯一的另一份，必须确保数据已经落盘。
    file.into_inner()
        .map_err(|e| format!("flush {}: {e}", out.display()))?
        .sync_all()
        .map_err(|e| format!("sync {}: {e}", out.display()))
}

fn copy_packets(
    mut a: Source,
    mut b: Source,
    out: BufWriter<File>,
) -> Result<BufWriter<File>, String> {
    let serial = a.headers[0].stream_serial();
    let mut writer = PacketWriter::new(out);
    let mut write = |packet: Packet, end: PacketWriteEndInfo, position: u64| {
        writer
            .write_packet(packet.data, serial, end, position)
            .map_err(|e| format!("write packet: {e}"))
    };
    let page_end = |packet: &Packet| {
        if packet.last_in_page() {
            PacketWriteEndInfo::EndPage
        } else {
            PacketWriteEndInfo::NormalPacket
        }
    };

    let [id, comment, setup] = a.headers;
    write(id, PacketWriteEndInfo::EndPage, 0)?;
    write(comment, PacketWriteEndInfo::NormalPacket, 0)?;
    write(setup, PacketWriteEndInfo::EndPage, 0)?;

    let mut length = 0;
    while let Some(packet) = next_packet(&mut a.reader) {
        let position = packet.absgp_page();
        if position != NO_POSITION {
            length = position;
        }
        // 原文件的最后一包也要收住当前页，否则它会和新音频的包挤进同一页。
        let end = if packet.last_in_stream() {
            PacketWriteEndInfo::EndPage
        } else {
            page_end(&packet)
        };
        write(packet, end, position)?;
    }
    let mut pending = next_packet(&mut b.reader);
    while let Some(packet) = pending {
        pending = next_packet(&mut b.reader);
        let position = match packet.absgp_page() {
            NO_POSITION => NO_POSITION,
            p => p + length,
        };
        let end = if pending.is_none() {
            PacketWriteEndInfo::EndStream
        } else {
            page_end(&packet)
        };
        write(packet, end, position)?;
    }
    Ok(writer.into_inner())
}

fn reencode(sources: &[&Path], out: BufWriter<File>) -> Result<BufWriter<File>, String> {
    let mut encoder = OggEncoder::new(out)?;
    for path in sources {
        let file = File::open(path).map_err(|e| format!("open {}: {e}", path.display()))?;
        let mut decoder = vorbis_rs::VorbisDecoder::new(BufReader::new(file))
            .map_err(|e| format!("decode {}: {e}", path.display()))?;
        while let Ok(Some(block)) = decoder.decode_audio_block() {
            if let Some(mono) = block.samples().first() {
                encoder.push(mono)?;
            }
        }
    }
    let mut out = encoder.finish()?;
    out.flush().map_err(|e| format!("flush: {e}"))?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: usize = 16_000;

    fn tone(seconds: usize, amplitude: f32) -> Vec<f32> {
        (0..seconds * RATE)
            .map(|i| (i as f32 * 0.3).sin() * amplitude)
            .collect()
    }

    fn write(path: &Path, samples: &[f32]) {
        let file = BufWriter::new(File::create(path).unwrap());
        let mut encoder = OggEncoder::new(file).unwrap();
        encoder.push(samples).unwrap();
        encoder.finish().unwrap().flush().unwrap();
    }

    fn decode(path: &Path) -> Vec<f32> {
        let mut decoder =
            vorbis_rs::VorbisDecoder::new(BufReader::new(File::open(path).unwrap())).unwrap();
        let mut out = Vec::new();
        while let Some(block) = decoder.decode_audio_block().unwrap() {
            out.extend_from_slice(block.samples()[0]);
        }
        out
    }

    fn peak(samples: &[f32]) -> f32 {
        samples.iter().fold(0.0, |m, v| m.max(v.abs()))
    }

    fn setup(first: usize, second: usize) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("m.ogg");
        write(&base, &tone(first, 0.2));
        write(&continuation_path(&base), &tone(second, 0.6));
        (dir, base)
    }

    // 拼好的文件要能从头播到尾：总时长对得上，前半是旧录音、后半是新录音。
    #[test]
    fn joins_two_recordings_into_one_playable_file() {
        let (dir, base) = setup(5, 3);
        assert!(absorb_continuation(&base).unwrap());

        let samples = decode(&base);
        let extra = samples.len() as i64 - (8 * RATE) as i64;
        assert!((0..=RATE as i64 / 10).contains(&extra), "extra {extra}");
        assert!((peak(&samples[RATE..4 * RATE]) - 0.2).abs() < 0.03);
        assert!((peak(&samples[6 * RATE..7 * RATE]) - 0.6).abs() < 0.05);
        assert_eq!(duration_ms(&base).unwrap(), 8000);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
        assert!(!absorb_continuation(&base).unwrap(), "nothing left to do");
    }

    // 可以反复继续录制。
    #[test]
    fn can_be_continued_more_than_once() {
        let (_dir, base) = setup(2, 2);
        absorb_continuation(&base).unwrap();
        write(&continuation_path(&base), &tone(4, 0.4));
        absorb_continuation(&base).unwrap();
        assert_eq!(duration_ms(&base).unwrap(), 8000);
        assert!((peak(&decode(&base)[5 * RATE..7 * RATE]) - 0.4).abs() < 0.05);
    }

    // 续录中途断电：两个文件都没有正常结尾，仍要尽量保住内容。
    #[test]
    fn recovers_from_truncated_recordings() {
        let (_dir, base) = setup(20, 20);
        for path in [base.clone(), continuation_path(&base)] {
            let bytes = std::fs::read(&path).unwrap();
            std::fs::write(&path, &bytes[..bytes.len() * 3 / 4]).unwrap();
        }
        absorb_continuation(&base).unwrap();
        let ms = duration_ms(&base).unwrap();
        assert!((20_000..40_000).contains(&ms), "{ms}");
        assert!(decode(&base).len() > 20 * RATE);
    }

    // 刚点「继续录制」就强退，新文件是空的：原录音不能受损。
    #[test]
    fn keeps_the_original_when_the_continuation_is_empty() {
        let (_dir, base) = setup(3, 1);
        std::fs::write(continuation_path(&base), b"").unwrap();
        absorb_continuation(&base).unwrap();
        assert_eq!(duration_ms(&base).unwrap(), 3000);
        assert!(!continuation_path(&base).exists());
    }

    // 在「删掉续录文件」与「改名」之间被打断：重来时直接采用已写完整的结果，
    // 而不是把同一段接两遍或丢掉。
    #[test]
    fn resumes_after_an_interrupted_join() {
        let (_dir, base) = setup(2, 1);
        join(&base, &continuation_path(&base), &joined_path(&base)).unwrap();
        std::fs::remove_file(continuation_path(&base)).unwrap();
        assert!(absorb_continuation(&base).unwrap());
        assert_eq!(duration_ms(&base).unwrap(), 3000);

        // 临时文件只写了一半就被打断：续录文件还在，整个重做。
        write(&continuation_path(&base), &tone(1, 0.5));
        std::fs::write(joined_path(&base), b"half").unwrap();
        assert!(absorb_continuation(&base).unwrap());
        assert_eq!(duration_ms(&base).unwrap(), 4000);
    }

    // 启动时要能找出上次没接完的录音；原录音已删掉的残片直接清理。
    #[test]
    fn finds_interrupted_continuations() {
        let (dir, base) = setup(1, 1);
        std::fs::write(joined_path(&base), b"half").unwrap();
        let stray = dir.path().join("gone.cont.ogg");
        std::fs::write(&stray, b"x").unwrap();
        write(&dir.path().join("other.ogg"), &tone(1, 0.1));
        assert_eq!(interrupted_in(dir.path()), vec![base]);
        assert!(!stray.exists());
    }

    // 启动恢复跨所有日期目录；界面重载时正在续录的那场还在写文件，绝不能碰。
    #[test]
    fn recovers_every_interrupted_meeting_except_the_active_one() {
        let dir = tempfile::tempdir().unwrap();
        for (day, id) in [("2026-01-02", "old"), ("2026-12-25", "active")] {
            let day = dir.path().join(day);
            std::fs::create_dir(&day).unwrap();
            let base = day.join(format!("{id}.ogg"));
            write(&base, &tone(2, 0.2));
            write(&continuation_path(&base), &tone(1, 0.2));
        }

        let found = super::super::recover_continuations(dir.path(), Some("active"));
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].meeting_id, "old");
        assert_eq!(found[0].transcript_path, "recordings/2026-01-02/old.jsonl");
        assert!((3000..3100).contains(&found[0].duration_ms));
        assert!(dir.path().join("2026-12-25/active.cont.ogg").exists());
        assert!(!dir.path().join("2026-01-02/old.cont.ogg").exists());
    }

    // 编码参数不同时退回重编码，结果同样可播。
    #[test]
    fn reencodes_when_encodings_differ() {
        use std::num::{NonZeroU8, NonZeroU32};
        let (_dir, base) = setup(2, 1);
        let mut other = vorbis_rs::VorbisEncoderBuilder::new(
            NonZeroU32::new(RATE as u32).unwrap(),
            NonZeroU8::new(1).unwrap(),
            File::create(continuation_path(&base)).unwrap(),
        )
        .unwrap()
        .bitrate_management_strategy(vorbis_rs::VorbisBitrateManagementStrategy::QualityVbr {
            target_quality: 0.9,
        })
        .build()
        .unwrap();
        other.encode_audio_block([tone(1, 0.6)]).unwrap();
        other.finish().unwrap();
        absorb_continuation(&base).unwrap();
        assert_eq!(duration_ms(&base).unwrap(), 3000);
    }
}

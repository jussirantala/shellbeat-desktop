//! Formats whose details matter: bandwidth, channels, and that nothing is added around the music.

use super::*;

/// Loudness of one frequency in one channel: 1.0 for a full-scale sine.
fn level(samples: &[f32], channel: usize, format: OutputFormat, hz: f64) -> f64 {
    let step = std::f64::consts::TAU * hz / f64::from(format.rate);
    let one: Vec<f32> = samples
        .iter()
        .copied()
        .skip(channel)
        .step_by(format.channels)
        .collect();
    let (mut re, mut im) = (0.0, 0.0);
    for (i, &sample) in one.iter().enumerate() {
        let (sin, cos) = (step * i as f64).sin_cos();
        re += f64::from(sample) * cos;
        im += f64::from(sample) * sin;
    }
    2.0 * re.hypot(im) / one.len() as f64
}

/// Level of everything between two frequencies, as if it were one sine.
fn band(samples: &[f32], channel: usize, format: OutputFormat, from: u32, to: u32) -> f64 {
    let blocks = samples.chunks_exact(format.rate as usize / 100 * format.channels);
    let count = blocks.len() as f64;
    let power = blocks.flat_map(|block| {
        let steps = (from..to).step_by(100);
        steps.map(move |hz| level(block, channel, format, hz.into()).powi(2))
    });
    (power.sum::<f64>() / count).sqrt()
}

/// When the first loud sample comes, in ms.
fn onset(samples: &[f32], format: OutputFormat) -> f64 {
    let first = samples
        .iter()
        .position(|sample| sample.abs() > 0.1)
        .unwrap();
    (first / format.channels) as f64 * 1000.0 / f64::from(format.rate)
}

const CD: OutputFormat = OutputFormat {
    rate: 44_100,
    channels: 2,
};

/// The fixtures are synthetic: half a second of silence, then 1 kHz (left 0.3, right 0.05), 13 kHz in both channels
/// and 14.2 kHz on the left until 2 s. Apple's encoder made them; no encoder for HE-AAC is on every test machine.
#[test]
fn he_aac_plays_in_full() {
    let dir = tempfile::tempdir().unwrap();
    for (name, data) in [
        ("he.m4a", &include_bytes!("he.m4a")[..]),
        ("he2.m4a", include_bytes!("he2.m4a")),
        ("he.aac", include_bytes!("he.aac")),
        ("he2.aac", include_bytes!("he2.aac")),
    ] {
        let path = write(&dir, name, data);
        let mut rig = Rig::new(CD);
        rig.load(&path, 0);
        let heard = rig.play_to_end();
        let frames = heard.len() / 2;
        // Apple's own decoder puts the sound at 498.7 and 496.1 ms, and at 594.5 and 591.9 ms in the ADTS files, whose
        // headers have no room for the encoder's delay.
        let sound_at = if name.ends_with("m4a") {
            assert_eq!(frames, 88_200, "{name}");
            assert_eq!(rig.player.duration_ms(), Some(2000), "{name}");
            497.5
        } else {
            assert!((93_000..=94_208).contains(&frames), "{name}: {frames}");
            assert_eq!(rig.player.duration_ms(), Some(2136), "{name}");
            593.0
        };
        assert!((onset(&heard, CD) - sound_at).abs() < 2.0, "{name}");
        let tone = &heard[88_200..132_300];
        for (channel, low, high) in [(0, 0.3, 0.141), (1, 0.05, 0.1)] {
            let level = level(tone, channel, CD, 1000.0);
            assert!((level - low).abs() < 0.015, "{name}: {level}");
            // The AAC core ends at 11 kHz.
            let band = band(tone, channel, CD, 12_000, 15_000);
            assert!((band - high).abs() < 0.02, "{name}: {band}");
        }

        let mut opened = Rig::new(CD);
        for seek_in_loaded in [true, false] {
            let rig = if seek_in_loaded {
                &mut rig
            } else {
                &mut opened
            };
            if seek_in_loaded {
                rig.player.seek(800);
            } else {
                rig.load(&path, 800);
            }
            let after = rig.play_to_end();
            assert!((after.len() as i64 / 2 - (frames as i64 - 35_280)).abs() < 50);
            let same = after[..20_000].iter().zip(&heard[70_560..]);
            let error = same.map(|(a, b)| (a - b).abs()).sum::<f32>() / 20_000.0;
            assert!(error < 0.001, "{name}: {error}");
        }
    }
}

/// WAV with a channel mask; every channel has its own tone of 400 Hz, 600 Hz and so on.
fn tones(mask: u32) -> Vec<u8> {
    let channels = mask.count_ones() as u16;
    let plain = wav(48_000, channels, 48_000, |frame, channel| {
        let phase = f64::from(frame) * (400.0 + 200.0 * f64::from(channel)) / 48_000.0;
        ((phase * std::f64::consts::TAU).sin() * 9830.4) as i16
    });
    let mut out = plain[..16].to_vec();
    out.extend(40u32.to_le_bytes());
    out.extend(0xfffeu16.to_le_bytes());
    out.extend(&plain[22..36]);
    out.extend([22, 0, 16, 0]);
    out.extend(mask.to_le_bytes());
    out.extend(1u16.to_le_bytes());
    out.extend(b"\0\0\0\0\x10\0\x80\0\0\xaa\0\x38\x9b\x71");
    out.extend(&plain[36..]);
    let size = out.len() as u32 - 8;
    out[4..8].copy_from_slice(&size.to_le_bytes());
    out
}

fn check_downmix(path: &Path, sides: &[[f64; 2]]) {
    let mut rig = Rig::new(STEREO);
    rig.load(path, 0);
    let heard = rig.play_to_end();
    let name = path.display();
    let sum = |side: usize| sides.iter().map(|gain| gain[side].abs()).sum::<f64>();
    let scale = 0.3 / sum(0).max(sum(1)).max(1.0);
    for (channel, gains) in sides.iter().enumerate() {
        for (side, gain) in gains.iter().enumerate() {
            let hz = 400.0 + 200.0 * channel as f64;
            let level = level(&heard[19_200..67_200], side, STEREO, hz);
            let expected = gain.abs() * scale;
            assert!(
                (level - expected).abs() < 0.012,
                "{name}: channel {channel}, side {side}: {level}, not {expected}"
            );
        }
    }
}

#[test]
fn surround_folds_to_stereo() {
    const H: f64 = std::f64::consts::FRAC_1_SQRT_2;
    let (left, right, center, none) = ([1.0, 0.0], [0.0, 1.0], [H, H], [0.0, 0.0]);
    let (left_rear, right_rear, rear) = ([H, 0.0], [0.0, H], [0.5, 0.5]);
    let dir = tempfile::tempdir().unwrap();
    let aac = &["-c:a", "aac", "-b:a", "512k"][..];
    let opus = &["-c:a", "libopus", "-b:a", "512k"][..];
    let five_one = [left, right, center, none, left_rear, right_rear];
    let six_one = [left, right, center, none, rear, left_rear, right_rear];
    let seven_one = [&five_one[..], &[left_rear, right_rear]].concat();
    // ffmpeg mixes up the channels when it encodes 5.0 or 6.1 to Opus, as its own decoder shows: see the next test.
    for (mask, sides, compressed) in [
        (
            0x7,
            &[left, right, center][..],
            &[("a.flac", &[][..]), ("a.opus", opus), ("a.m4a", aac)][..],
        ),
        (
            0x33,
            &[left, right, left_rear, right_rear],
            &[("a.flac", &[]), ("a.opus", opus)],
        ),
        (
            0x37,
            &[left, right, center, left_rear, right_rear],
            &[("a.aac", aac)],
        ),
        (
            0x3f,
            &five_one,
            &[
                ("a.flac", &[]),
                ("a.opus", opus),
                ("a.m4a", aac),
                ("a.aac", aac),
                ("a.mka", aac),
                ("b.mka", opus),
            ],
        ),
        (0x70f, &six_one, &[("a.flac", &[])]),
        (
            0x63f,
            &seven_one,
            &[("a.flac", &[]), ("a.opus", opus), ("a.m4a", aac)],
        ),
    ] {
        let wav = write(&dir, "a.wav", &tones(mask));
        check_downmix(&wav, sides);
        for (name, arguments) in compressed {
            if let Some(path) = encode(&wav, name, arguments) {
                check_downmix(&path, sides);
            }
        }
    }
}

/// The channel orders of RFC 7845, section 5.1.1.2.
#[test]
fn opus_surround_layouts() {
    use opusic_sys as sys;
    const H: f32 = std::f32::consts::FRAC_1_SQRT_2;
    let (left, right, center, rear) = ([1.0, 0.0], [0.0, 1.0], [H, H], [0.5, 0.5]);
    let (left_side, right_side, none) = ([H, 0.0], [0.0, H], [0.0, 0.0]);
    let five = [left, center, right, left_side, right_side];
    let seven = [&five[..], &[rear, none]].concat();
    for sides in [&five[..], &seven] {
        let channels = sides.len();
        let (mut streams, mut coupled) = (0, 0);
        let mut mapping = vec![0; channels];
        let encoder = unsafe {
            sys::opus_multistream_surround_encoder_create(
                48_000,
                channels as i32,
                1,
                &mut streams,
                &mut coupled,
                mapping.as_mut_ptr(),
                sys::OPUS_APPLICATION_AUDIO,
                &mut 0,
            )
        };
        assert!(!encoder.is_null());
        let packets = opus_packets(channels, |pcm, packet| unsafe {
            sys::opus_multistream_encode_float(
                encoder,
                pcm.as_ptr(),
                OPUS_FRAME as i32,
                packet.as_mut_ptr(),
                packet.len() as i32,
            )
        });
        unsafe { sys::opus_multistream_encoder_destroy(encoder) };
        let mut head = b"OpusHead\x01\0\0\0\0\0\0\0\0\0\x01".to_vec();
        head[9] = channels as u8;
        head.extend([streams as u8, coupled as u8]);
        head.extend(mapping);
        let (heard, layout) = decode_opus(&head, &packets);
        let rows = gains(&layout, 2);
        let sum: f32 = sides.iter().map(|gain| gain[0]).sum();
        for (channel, sides) in sides.iter().enumerate() {
            for (side, gain) in sides.iter().enumerate() {
                let mixed: Vec<f32> = heard[48_000 / 2 * channels..]
                    .chunks_exact(channels)
                    .map(|frame| frame.iter().zip(&rows).map(|(s, row)| s * row[side]).sum())
                    .collect();
                let mono = OutputFormat {
                    rate: 48_000,
                    channels: 1,
                };
                let level = level(&mixed, 0, mono, 400.0 + 200.0 * channel as f64);
                let expected = f64::from(0.2 * gain / sum);
                assert!(
                    (level - expected).abs() < 0.012,
                    "{channels} channels, {channel}, side {side}: {level}, not {expected}"
                );
            }
        }
    }
}

const OPUS_FRAME: usize = 960;

/// One second with a tone of its own in every channel: 400 Hz, 600 Hz and so on.
fn opus_packets(channels: usize, mut encode: impl FnMut(&[f32], &mut [u8]) -> i32) -> Vec<Vec<u8>> {
    let packets = (0..50).map(|block| {
        let pcm: Vec<f32> = (0..OPUS_FRAME * channels)
            .map(|i| {
                let hz = 400.0 + 200.0 * (i % channels) as f32;
                let time = (i / channels + block * OPUS_FRAME) as f32 / 48_000.0;
                (time * hz * std::f32::consts::TAU).sin() * 0.2
            })
            .collect();
        let mut packet = vec![0u8; 12_000];
        let length = encode(&pcm, &mut packet);
        packet.truncate(usize::try_from(length).unwrap());
        packet
    });
    packets.collect()
}

fn decode_opus(head: &[u8], packets: &[Vec<u8>]) -> (Vec<f32>, Channels) {
    let head = opus::Head::parse(head, false).unwrap();
    let mut decoder = opus::Opus::new(&head).unwrap();
    let (mut heard, mut block, mut layout) = (Vec::new(), Vec::new(), Channels::None);
    for packet in packets {
        layout = decoder
            .decode(packet, &mut block)
            .unwrap()
            .channels()
            .clone();
        heard.extend(&block);
    }
    (heard, layout)
}

#[test]
fn opus_mapping_families_above_1() {
    let dir = tempfile::tempdir().unwrap();
    let wav = write(&dir, "a.wav", &tones(0x33));
    let encode = |family: &str| {
        let arguments = ["-c:a", "libopus", "-b:a", "512k", "-mapping_family", family];
        encode(&wav, "a.opus", &arguments)
    };
    if let Some(path) = encode("255") {
        check_downmix(&path, &[[1.0, 0.0], [0.0, 1.0], [1.0, 0.0], [0.0, 1.0]]);
        let mut rig = Rig::new(STEREO);
        rig.load(&path, 0);
        assert_eq!(rig.play_to_end().len(), 96_000);
        assert_eq!(rig.player.duration_ms(), Some(1000));
        rig.player.seek(700);
        assert_eq!(rig.play_to_end().len(), 28_800);
    }
    if let Some(path) = encode("2") {
        check_downmix(&path, &[[0.5, 0.5], [0.5, -0.5], [0.0, 0.0], [0.0, 0.0]]);
    }
}

/// Family 3 stores a matrix that turns the coded channels into ambisonics. ffmpeg cannot write it.
#[test]
fn opus_projection() {
    use opusic_sys as sys;
    let (mut streams, mut coupled, mut size) = (0, 0, 0);
    let mut matrix = vec![0u8; 256];
    let encoder = unsafe {
        sys::opus_projection_ambisonics_encoder_create(
            48_000,
            4,
            3,
            &mut streams,
            &mut coupled,
            sys::OPUS_APPLICATION_AUDIO,
            &mut 0,
        )
    };
    assert!(!encoder.is_null());
    unsafe {
        let get = sys::OPUS_PROJECTION_GET_DEMIXING_MATRIX_SIZE_REQUEST;
        sys::opus_projection_encoder_ctl(encoder, get, &mut size);
        let get = sys::OPUS_PROJECTION_GET_DEMIXING_MATRIX_REQUEST;
        sys::opus_projection_encoder_ctl(encoder, get, matrix.as_mut_ptr(), size);
    }
    let packets = opus_packets(4, |pcm, packet| unsafe {
        sys::opus_projection_encode_float(
            encoder,
            pcm.as_ptr(),
            OPUS_FRAME as i32,
            packet.as_mut_ptr(),
            packet.len() as i32,
        )
    });
    unsafe { sys::opus_projection_encoder_destroy(encoder) };
    let mut head = b"OpusHead\x01\x04\0\0\0\0\0\0\0\0\x03".to_vec();
    head.extend([streams as u8, coupled as u8]);
    head.extend(&matrix[..size as usize]);
    let (heard, layout) = decode_opus(&head, &packets);
    assert_eq!(gains(&layout, 2)[1], [0.5, -0.5]);
    let format = OutputFormat {
        rate: 48_000,
        channels: 4,
    };
    for channel in 0..4 {
        let level = level(
            &heard[96_000..],
            channel,
            format,
            400.0 + 200.0 * channel as f64,
        );
        assert!((level - 0.2).abs() < 0.03, "{channel}: {level}");
    }
    head.truncate(30);
    assert_eq!(opus::Head::parse(&head, false), None);
}

/// Encoder delay and padding are gone: the music starts and ends with the sample it did before.
#[test]
fn nothing_is_added_around_the_music() {
    let dir = tempfile::tempdir().unwrap();
    let data = two_tones(48_000);
    let wav = write(&dir, "a.wav", &data);
    let original: Vec<f32> = data[44..]
        .as_chunks()
        .0
        .iter()
        .map(|sample| f32::from(i16::from_le_bytes(*sample)) / 32768.0)
        .collect();
    let formats: [(&str, &[&str]); 7] = [
        ("a.m4a", &["-c:a", "aac", "-b:a", "256k"]),
        (
            "fragmented.m4a",
            &[
                "-c:a",
                "aac",
                "-b:a",
                "256k",
                "-movflags",
                "+frag_keyframe+empty_moov+delay_moov",
            ],
        ),
        ("a.mp3", &["-b:a", "256k"]),
        ("vbr.mp3", &["-q:a", "0"]),
        ("a.opus", &["-c:a", "libopus", "-b:a", "256k"]),
        (
            "opus.m4a",
            &["-c:a", "libopus", "-b:a", "256k", "-f", "mp4"],
        ),
        (
            "a.ogg",
            &["-c:a", "vorbis", "-strict", "-2", "-b:a", "256k"],
        ),
    ];
    for (name, arguments) in formats {
        let Some(path) = encode(&wav, name, arguments) else {
            continue;
        };
        let mut rig = Rig::new(STEREO);
        rig.load(&path, 0);
        let heard = rig.play_to_end();
        // A fragmented file does not say how long it is, and from ffmpeg 9.1 on not how much of its last frame is music.
        let fragmented = name == "fragmented.m4a";
        let padding = if fragmented { 0..2048 } else { 0..1 };
        let extra = heard.len().checked_sub(192_000);
        assert!(
            extra.is_some_and(|n| padding.contains(&n)),
            "{name}: {extra:?}"
        );
        let duration = (!fragmented).then_some(2000);
        assert_eq!(rig.player.duration_ms(), duration, "{name}");
        // One frame too early or late makes a difference of 0.018 here, and the codecs stay below 0.006.
        for at in [0, 50_000, 190_000] {
            let pairs = heard[at..at + 1000].iter().zip(&original[at..]);
            let error = pairs.map(|(a, b)| (a - b).abs()).sum::<f32>() / 1000.0;
            assert!(error < 0.009, "{name} at {at}: {error}");
        }
    }
    // Matroska counts in whole ms.
    for (name, arguments) in [
        ("a.mka", &["-c:a", "aac"][..]),
        ("opus.mka", &["-c:a", "libopus"]),
    ] {
        let Some(path) = encode(&wav, name, arguments) else {
            continue;
        };
        let mut rig = Rig::new(STEREO);
        rig.load(&path, 0);
        let ms = rig.play_to_end().len() as f64 / 96.0;
        assert!((ms - 2000.0).abs() <= 1.0, "{name}: {ms}");
    }
}

/// Every bit of 24-bit and floating-point music arrives, at high sample rates too.
#[test]
fn lossless_formats_are_exact() {
    let dir = tempfile::tempdir().unwrap();
    let formats: [(&str, &[&str], u32); 11] = [
        ("s24.wav", &["-c:a", "pcm_s24le"], 44_100), // ffmpeg writes these three as WAVE_FORMAT_EXTENSIBLE
        ("s32.wav", &["-c:a", "pcm_s32le"], 96_000),
        ("s24.wav", &["-c:a", "pcm_s24le"], 192_000),
        ("f32.wav", &["-c:a", "pcm_f32le"], 48_000),
        ("f64.wav", &["-c:a", "pcm_f64le"], 48_000),
        ("s24.aiff", &["-c:a", "pcm_s24be"], 96_000),
        ("f32.aiff", &["-c:a", "pcm_f32be"], 44_100),
        ("s24.flac", &["-sample_fmt", "s32"], 96_000),
        ("s24.flac", &["-sample_fmt", "s32"], 192_000),
        ("s24.m4a", &["-c:a", "alac", "-sample_fmt", "s32p"], 44_100),
        ("s24.m4a", &["-c:a", "alac", "-sample_fmt", "s32p"], 96_000),
    ];
    for (name, arguments, rate) in formats {
        let wav = write(&dir, "a.wav", &wav(rate, 2, rate, ramp));
        // So quiet that 16 bits would lose most of it.
        let quiet = "aformat=sample_fmts=flt,volume=0.0078125:precision=float";
        let arguments = [&["-af", quiet], arguments].concat();
        let Some(path) = encode(&wav, name, &arguments) else {
            return;
        };
        let mut rig = Rig::new(OutputFormat { rate, channels: 2 });
        rig.load(&path, 0);
        for from in [0, 500] {
            if from > 0 {
                rig.player.seek(from.into());
            }
            let heard = rig.play_to_end();
            assert_eq!(rig.player.duration_ms(), Some(1000), "{name}");
            let first = rate * from / 1000;
            assert_eq!(heard.len() as u32, (rate - first) * 2, "{name}");
            for (i, sample) in heard.iter().enumerate() {
                let original = ramp(first + i as u32 / 2, i as u16 % 2);
                let expected = f32::from(original) / 32768.0 / 128.0;
                assert!((sample - expected).abs() < 2.4e-7, "{name} {rate} at {i}");
            }
        }
    }
    for (name, arguments, precision) in [
        ("u8.wav", &["-c:a", "pcm_u8"][..], 0.01),
        ("mulaw.wav", &["-c:a", "pcm_mulaw"], 0.03),
        ("s16.aiff", &["-c:a", "pcm_s16be"], 0.0),
        ("s16.m4a", &["-c:a", "alac"], 0.0),
    ] {
        let wav = write(&dir, "a.wav", &wav(48_000, 2, 48_000, ramp));
        let Some(path) = encode(&wav, name, arguments) else {
            return;
        };
        let mut rig = Rig::new(STEREO);
        rig.load(&path, 0);
        let heard = rig.play_to_end();
        assert_eq!(heard.len(), 96_000, "{name}");
        for (i, sample) in heard.iter().enumerate() {
            let expected = f32::from(ramp(i as u32 / 2, i as u16 % 2)) / 32768.0;
            assert!((sample - expected).abs() <= precision, "{name} at {i}");
        }
    }
}

/// An MP3 file with a VBRI table in place of its Xing frame, and one without either.
fn other_headers(mp3: &[u8]) -> [Vec<u8>; 2] {
    let start = frames::find(&mut io::Cursor::new(mp3.to_vec()), true)
        .unwrap()
        .unwrap();
    let input = Box::new(io::Cursor::new(mp3.to_vec()));
    let mut reader = frames::FrameReader::open(input, start, &|_| true).unwrap();
    let mut packets = Vec::new();
    while let Some(packet) = reader.next_packet().unwrap() {
        packets.push(packet.data.to_vec());
    }
    const STEP: usize = 10;
    let mut table = packets[0].clone();
    table[4..].fill(0);
    let entries = packets.len().div_ceil(STEP);
    let mut vbri = b"VBRI\0\x01\0\0\0\0\0\0\0\0".to_vec();
    vbri.extend((packets.len() as u32).to_be_bytes());
    for field in [entries, 1, 2, STEP] {
        vbri.extend((field as u16).to_be_bytes());
    }
    for (i, step) in packets.chunks(STEP).enumerate() {
        // The first entry includes the table's own frame.
        let own = if i == 0 { table.len() } else { 0 };
        let length = own + step.iter().map(Vec::len).sum::<usize>();
        vbri.extend((length as u16).to_be_bytes());
    }
    let audio = packets.concat();
    table.resize(table.len().max(36 + vbri.len()), 0);
    table[36..36 + vbri.len()].copy_from_slice(&vbri);
    [[table, audio.clone()].concat(), audio]
}

/// The pitch rises steadily, so what is heard tells its time. `table` files are jumped into; the others have nothing
/// that says where a time is, so everything before it is waited for.
#[test]
fn a_variable_bitrate_stream_seeks_where_it_was_asked() {
    let dir = tempfile::tempdir().unwrap();
    let mut noise = 1u32;
    let mut random = Vec::new();
    for _ in 0..960_000 {
        noise = noise.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        random.push((noise >> 18) as i16 - 8192);
    }
    // Noise on the right makes the first half take many more bits than the second.
    let sweep = wav(48_000, 2, 960_000, |frame, channel| {
        let time = f64::from(frame) / 48_000.0;
        match channel {
            0 => ((time * (400.0 + 50.0 * time) * std::f64::consts::TAU).sin() * 16_000.0) as i16,
            _ if frame < 480_000 => random[frame as usize],
            _ => 0,
        }
    });
    let wav = write(&dir, "a.wav", &sweep);
    let vbr = ["-q:a", "2", "-joint_stereo", "0"];
    let (Some(mp3), Some(aac)) = (
        encode(&wav, "vbr.mp3", &vbr),
        encode(&wav, "a.aac", &["-c:a", "aac", "-b:a", "192k"]),
    ) else {
        return;
    };
    let mp3 = std::fs::read(mp3).unwrap();
    let [vbri, bare] = other_headers(&mp3);
    for (name, data, table) in [
        ("xing.mp3", mp3, true),
        ("vbri.mp3", vbri, true),
        ("bare.mp3", bare, false),
        ("a.aac", std::fs::read(aac).unwrap(), false),
    ] {
        let cache = StreamCache::new(&dir.path().join("stream"));
        let mut fetch = Slow::new(data);
        fetch.crawl_ms = if table { 10 } else { 2 };
        let source = stream(&cache, name, fetch, None);
        let AudioSource::Stream { job, .. } = source.clone() else {
            unreachable!()
        };
        let mut rig = Rig::new(STEREO);
        rig.player.load(source, 16_000, true);
        let heard_at = |rig: &Rig, ms: u64| {
            rig.wait_for(BackendStatus::Playing);
            assert_eq!(rig.player.position_ms(), ms, "{name}");
            let mut heard = Vec::new();
            while heard.len() < 19_200 {
                heard.extend(rig.pull(0));
            }
            let middle = heard.len() as f64 / 96.0 / 2.0;
            (frequency(&heard, STEREO) - 400.0) * 10.0 - middle
        };
        let landed = heard_at(&rig, 16_000);
        let allowance = if table { 250.0 } else { 40.0 };
        assert!((landed - 16_000.0).abs() < allowance, "{name}: {landed}");
        if table {
            assert!(job.file.first_gap(0).is_some(), "{name}: waited for all");
        }
        rig.player.seek(2000);
        let landed = heard_at(&rig, 2000);
        assert!((landed - 2000.0).abs() < 40.0, "{name}: {landed}");
    }
}

/// A seek that has to wait gives way to the next one.
#[test]
fn a_waiting_seek_can_be_replaced() {
    let dir = tempfile::tempdir().unwrap();
    let wav = write(&dir, "a.wav", &wav(48_000, 2, 960_000, ramp));
    let Some(path) = encode(&wav, "a.aac", &["-c:a", "aac", "-b:a", "192k"]) else {
        return;
    };
    let cache = StreamCache::new(&dir.path().join("stream"));
    let mut fetch = Slow::new(std::fs::read(path).unwrap());
    fetch.crawl_ms = 100; // the whole file would take more than 10 s
    let mut rig = Rig::new(STEREO);
    let source = stream(&cache, "a.aac", fetch, None);
    rig.player.load(source, 0, true);
    rig.wait_for(BackendStatus::Playing);
    rig.player.seek(19_000);
    assert_eq!(rig.player.status(), BackendStatus::Loading);
    let before = Instant::now();
    rig.player.seek(100);
    rig.wait_for(BackendStatus::Playing);
    assert!(before.elapsed() < Duration::from_secs(5));
    assert_eq!(rig.player.position_ms(), 100);
}

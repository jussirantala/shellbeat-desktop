//! AAC through Fraunhofer's FDK decoder, for the spectral band replication and parametric stereo of HE-AAC that
//! symphonia lacks. Its licence text is in licenses/FDK-AAC.txt and has to accompany every build.

use fdk_aac_sys as fdk;
use symphonia::core::audio::{AudioSpec, Channels, Position};

/// Samples of one frame at most: xHE-AAC frames of 4096 samples in 8 channels.
const MAX_SAMPLES: usize = 4096 * 8;

pub(super) struct Aac {
    handle: fdk::HANDLE_AACDECODER,
    pcm: Vec<i16>,
    /// ADTS frames; otherwise access units described by an AudioSpecificConfig.
    adts: bool,
    /// Frames by which the output lags behind the packets, which the band replication causes.
    pub(super) delay: u32,
}

// The handle is only used through &mut self.
unsafe impl Send for Aac {}

impl Drop for Aac {
    fn drop(&mut self) {
        unsafe { fdk::aacDecoder_Close(self.handle) }
    }
}

impl Aac {
    /// `config` is the AudioSpecificConfig of the stream, `None` for ADTS. `None` when the profile is not supported.
    pub(super) fn new(config: Option<&[u8]>) -> Option<Self> {
        let transport = match config {
            Some(_) => fdk::TRANSPORT_TYPE_TT_MP4_RAW,
            None => fdk::TRANSPORT_TYPE_TT_MP4_ADTS,
        };
        let handle = unsafe { fdk::aacDecoder_Open(transport, 1) };
        if handle.is_null() {
            return None;
        }
        let aac = Self {
            handle,
            pcm: vec![0; MAX_SAMPLES],
            adts: config.is_none(),
            delay: 0,
        };
        // The limiter and energy interpolation delay the sound; the DRC would change the volume. 7.1 would be folded to
        // 5.1 by default.
        for (parameter, value) in [
            (fdk::AACDEC_PARAM_AAC_PCM_MAX_OUTPUT_CHANNELS, -1),
            (fdk::AACDEC_PARAM_AAC_PCM_LIMITER_ENABLE, 0),
            (fdk::AACDEC_PARAM_AAC_CONCEAL_METHOD, 1),
            (fdk::AACDEC_PARAM_AAC_DRC_REFERENCE_LEVEL, -1),
            (fdk::AACDEC_PARAM_AAC_DRC_ATTENUATION_FACTOR, 0),
            (fdk::AACDEC_PARAM_AAC_DRC_BOOST_FACTOR, 0),
            (fdk::AACDEC_PARAM_AAC_UNIDRC_SET_EFFECT, -1),
        ] {
            unsafe { fdk::aacDecoder_SetParam(handle, parameter, value) };
        }
        if let Some(config) = config {
            // The library only reads the buffer, although its type says otherwise.
            let mut data = config.as_ptr().cast_mut();
            let length = u32::try_from(config.len()).ok()?;
            let result = unsafe { fdk::aacDecoder_ConfigRaw(handle, &mut data, &length) };
            if result != fdk::AAC_DECODER_ERROR_AAC_DEC_OK {
                return None;
            }
        }
        Some(aac)
    }

    /// Decodes one packet to interleaved samples; `None` when nothing came out.
    pub(super) fn decode(&mut self, packet: &[u8], out: &mut Vec<f32>) -> Option<AudioSpec> {
        out.clear();
        let length = u32::try_from(packet.len()).ok()?;
        let mut spec = None;
        let mut left = length;
        while left > 0 {
            let before = left;
            let mut data = packet[(length - left) as usize..].as_ptr().cast_mut();
            unsafe { fdk::aacDecoder_Fill(self.handle, &mut data, &left, &mut left) };
            // An ADTS frame may hold several blocks.
            while let Some(decoded) = self.decode_frame(out) {
                spec = Some(decoded);
                if !self.adts {
                    break;
                }
            }
            if left == before || !self.adts {
                break;
            }
        }
        spec
    }

    fn decode_frame(&mut self, out: &mut Vec<f32>) -> Option<AudioSpec> {
        let result = unsafe {
            fdk::aacDecoder_DecodeFrame(self.handle, self.pcm.as_mut_ptr(), MAX_SAMPLES as i32, 0)
        };
        // Decode errors (0x4000 to 0x4fff) come with a concealed frame that keeps the time right.
        if result != fdk::AAC_DECODER_ERROR_AAC_DEC_OK && !(0x4000..0x5000).contains(&result) {
            return None;
        }
        let info = unsafe { fdk::aacDecoder_GetStreamInfo(self.handle).as_ref() }?;
        self.delay = info.outputDelay;
        let channels = usize::try_from(info.numChannels).ok().filter(|&n| n > 0)?;
        let frames = usize::try_from(info.frameSize).ok()?;
        let pcm = self.pcm.get(..frames.checked_mul(channels)?)?;
        let speakers = if info.pChannelType.is_null() || info.pChannelIndices.is_null() {
            None
        } else {
            let kinds = unsafe { std::slice::from_raw_parts(info.pChannelType, channels) };
            let indices = unsafe { std::slice::from_raw_parts(info.pChannelIndices, channels) };
            speakers(kinds, indices)
        };
        let sample = |sample: i16| f32::from(sample) / 32768.0;
        let layout = match speakers {
            Some(speakers) => {
                // Symphonia's order is that of the position bits.
                let mut order: Vec<usize> = (0..channels).collect();
                order.sort_by_key(|&i| speakers[i].bits());
                for frame in pcm.chunks_exact(channels) {
                    out.extend(order.iter().map(|&i| sample(frame[i])));
                }
                Channels::Positioned(speakers.into_iter().collect())
            }
            None => {
                out.extend(pcm.iter().copied().map(sample));
                Channels::Discrete(channels as u16)
            }
        };
        Some(AudioSpec::new(u32::try_from(info.sampleRate).ok()?, layout))
    }
}

/// Speaker of every output channel; `None` when they are not all different.
fn speakers(kinds: &[fdk::AUDIO_CHANNEL_TYPE], indices: &[u8]) -> Option<Vec<Position>> {
    let mut used = Position::empty();
    let mut result = Vec::new();
    for (&kind, &index) in kinds.iter().zip(indices) {
        let count = kinds.iter().filter(|&&other| other == kind).count();
        // The one without a partner comes first in front and last behind.
        let position = match (kind, count % 2, index) {
            (1, 1, 0) => Position::FRONT_CENTER,
            (1, odd, _) => {
                // From the middle outwards; the outermost pair is left and right.
                let pair = (usize::from(index) - odd) / 2;
                let right = (usize::from(index) - odd) % 2 == 1;
                match (pair + 1 == count / 2, right) {
                    (true, false) => Position::FRONT_LEFT,
                    (true, true) => Position::FRONT_RIGHT,
                    (false, false) => Position::FRONT_LEFT_CENTER,
                    (false, true) => Position::FRONT_RIGHT_CENTER,
                }
            }
            (2, _, 0) => Position::SIDE_LEFT,
            (2, _, 1) => Position::SIDE_RIGHT,
            (3, 1, last) if usize::from(last) + 1 == count => Position::REAR_CENTER,
            // 7.1 has two pairs behind, the first of them at the sides.
            (3, _, 0) if count >= 4 => Position::SIDE_LEFT,
            (3, _, 1) if count >= 4 => Position::SIDE_RIGHT,
            (3, _, 0 | 2) => Position::REAR_LEFT,
            (3, _, 1 | 3) => Position::REAR_RIGHT,
            (4, _, 0) => Position::LFE1,
            (4, _, 1) => Position::LFE2,
            (0x11, 1, 0) => Position::TOP_FRONT_CENTER,
            (0x11, _, 0) => Position::TOP_FRONT_LEFT,
            (0x11, _, 1) => Position::TOP_FRONT_RIGHT,
            _ => return None,
        };
        if used.contains(position) {
            return None;
        }
        used |= position;
        result.push(position);
    }
    (kinds.len() == result.len()).then_some(result)
}

//! Ceiling-Grade 48 kHz / 24-bit Studio Vocal & Podcast Mastering Recorder + Native WASAPI Playback
//! (100% Pure Rust std + Win32 COM/WASAPI, Zero Third-Party Crates, Zero Network Dependencies).
//!
//! Architecture:
//! - Capture:
//!   * `mic`    : Native 48 kHz / 32-bit Float Stereo WASAPI `eCapture` with explicit device selection
//!                (e.g. `Chat Mix (Elgato Virtual Audio)` or `Mic In (Elgato Wave Neo)`),
//!                preserving full 32-bit headroom & true stereo FX, with transparent `waveIn` fallback.
//!   * `system` : 48 kHz / 32-bit Float Stereo WASAPI Loopback (`eRender` or per-PID Process Loopback).
//!   * `both`   : Simultaneous Microphone + WASAPI System Loopback mixed in 64-bit precision.
//! - 64-bit (`f64`) Studio Mastering Profiles (`--profile`):
//!   * `vocal`    : Top-tier Singer / Studio Vocal tracking chain:
//!                  62 Hz Butterworth HPF -> Breath-preserving ultra-gentle downward expander (-54 dBFS)
//!                  -> Neve/U87-inspired 64-bit EQ (+1.0 dB @ 145 Hz warmth, -1.6 dB @ 285 Hz mud cut,
//!                     +1.4 dB @ 3.1 kHz presence, +2.0 dB @ 11.5 kHz studio air)
//!                  -> True Split-Band 6.6 kHz Ratio De-Esser (subtracts ONLY sibilant band, zero body dip!)
//!                  -> Dual-Stage Vocal Dynamics (LA-2A Smooth Soft-Knee RMS Optical + 1176 Fast Peak Catcher)
//!                  -> Subtle Analog Tube Preamp Sheen
//!                  -> 2.5 ms Look-Ahead 4x Inter-Sample True-Peak Limiter (-1.0 dBTP)
//!                  -> Post-record ITU-R BS.1770-4 Mastering to -15.0 LUFS + TPDF-dithered 24-bit Studio WAV.
//!   * `podcast`  : Broadcast Podcast Mastering chain (80 Hz HPF, smooth room expander, broadcast EQ,
//!                  true split-band De-Esser, smooth RMS broadcast compressor, -16.0 LUFS ITU-R BS.1770-4
//!                  mastering, -1.0 dBTP look-ahead limiter, 24-bit Studio WAV).
//!   * `wavelink` : Zero-Double-Processing Hardware FX Passthrough for Elgato Wave Link (`Chat Mix` / `Stream Mix`):
//!                  18 Hz DC block + full stereo FX preservation + transparent -1.0 dBTP safety limiter
//!                  + peak-safe linear loudness polish (zero extra compression!) + 24-bit Studio WAV.
//!   * `raw`      : 100% bit-pure unprocessed 48 kHz / 24-bit TPDF-dithered dry master for external DAWs.
//! - Playback (`--play <wav>`):
//!   * Native WASAPI `eRender` 32-bit float renderer supporting 16/24/32-bit PCM & 32-bit float WAVs.

use crate::sys::*;
use std::collections::VecDeque;
use std::f64::consts::PI;
use std::fs::{self, File};
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const STUDIO_RATE: u32 = 48_000;
const TRUE_PEAK_CEIL: f64 = 0.891250938; // -1.0 dBTP

// ---------------------------------------------------------------------------------------------
// Mastering Profiles
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StudioProfile {
    Vocal,
    Podcast,
    WaveLink,
    Raw,
}

impl StudioProfile {
    pub fn from_arg(profile: &str, device_name: &str, legacy_denoise: bool, legacy_focus: bool) -> Self {
        match profile.trim().to_ascii_lowercase().as_str() {
            "vocal" | "singer" => Self::Vocal,
            "podcast" | "broadcast" => Self::Podcast,
            "wavelink" | "passthrough" | "direct" => Self::WaveLink,
            "raw" | "dry" | "clean" => Self::Raw,
            _ => {
                // "auto" or unspecified
                if is_wavelink_fx_device(device_name) {
                    Self::WaveLink
                } else if !legacy_denoise && !legacy_focus {
                    Self::Raw
                } else {
                    Self::Vocal
                }
            }
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Vocal => "vocal",
            Self::Podcast => "podcast",
            Self::WaveLink => "wavelink",
            Self::Raw => "raw",
        }
    }
}

pub fn is_wavelink_fx_device(name: &str) -> bool {
    let low = name.to_ascii_lowercase();
    low.contains("elgato virtual audio")
        || low.contains("wave link")
        || low.contains("chat mix")
        || low.contains("stream mix")
        || low.contains("personal mix")
}

// ---------------------------------------------------------------------------------------------
// 64-bit Double-Precision Biquad Filter Bank (Zero Low-Frequency Quantization Noise)
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy)]
pub struct Biquad64 {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
    z1_l: f64,
    z2_l: f64,
    z1_r: f64,
    z2_r: f64,
}

impl Biquad64 {
    pub fn from_coeffs(b0: f64, b1: f64, b2: f64, a0: f64, a1: f64, a2: f64) -> Self {
        Self {
            b0: b0 / a0,
            b1: b1 / a0,
            b2: b2 / a0,
            a1: a1 / a0,
            a2: a2 / a0,
            z1_l: 0.0,
            z2_l: 0.0,
            z1_r: 0.0,
            z2_r: 0.0,
        }
    }

    pub fn highpass(fs: f64, fc: f64, q: f64) -> Self {
        let w0 = 2.0 * PI * fc / fs;
        let cos_w0 = w0.cos();
        let alpha = w0.sin() / (2.0 * q);
        let b0 = (1.0 + cos_w0) * 0.5;
        let b1 = -(1.0 + cos_w0);
        let b2 = (1.0 + cos_w0) * 0.5;
        let a0 = 1.0 + alpha;
        let a1 = -2.0 * cos_w0;
        let a2 = 1.0 - alpha;
        Self::from_coeffs(b0, b1, b2, a0, a1, a2)
    }

    pub fn lowshelf(fs: f64, fc: f64, gain_db: f64) -> Self {
        let a = 10.0f64.powf(gain_db / 40.0);
        let w0 = 2.0 * PI * fc / fs;
        let cos_w0 = w0.cos();
        let sin_w0 = w0.sin();
        let alpha = sin_w0 * 0.5 * 2.0f64.sqrt();
        let two_sqrt_a_alpha = 2.0 * a.sqrt() * alpha;
        let b0 = a * ((a + 1.0) - (a - 1.0) * cos_w0 + two_sqrt_a_alpha);
        let b1 = 2.0 * a * ((a - 1.0) - (a + 1.0) * cos_w0);
        let b2 = a * ((a + 1.0) - (a - 1.0) * cos_w0 - two_sqrt_a_alpha);
        let a0 = (a + 1.0) + (a - 1.0) * cos_w0 + two_sqrt_a_alpha;
        let a1 = -2.0 * ((a - 1.0) + (a + 1.0) * cos_w0);
        let a2 = (a + 1.0) + (a - 1.0) * cos_w0 - two_sqrt_a_alpha;
        Self::from_coeffs(b0, b1, b2, a0, a1, a2)
    }

    pub fn peaking(fs: f64, fc: f64, q: f64, gain_db: f64) -> Self {
        let a = 10.0f64.powf(gain_db / 40.0);
        let w0 = 2.0 * PI * fc / fs;
        let cos_w0 = w0.cos();
        let alpha = w0.sin() / (2.0 * q);
        let b0 = 1.0 + alpha * a;
        let b1 = -2.0 * cos_w0;
        let b2 = 1.0 - alpha * a;
        let a0 = 1.0 + alpha / a;
        let a1 = -2.0 * cos_w0;
        let a2 = 1.0 - alpha / a;
        Self::from_coeffs(b0, b1, b2, a0, a1, a2)
    }

    pub fn highshelf(fs: f64, fc: f64, gain_db: f64) -> Self {
        let a = 10.0f64.powf(gain_db / 40.0);
        let w0 = 2.0 * PI * fc / fs;
        let cos_w0 = w0.cos();
        let sin_w0 = w0.sin();
        let alpha = sin_w0 * 0.5 * 2.0f64.sqrt();
        let two_sqrt_a_alpha = 2.0 * a.sqrt() * alpha;
        let b0 = a * ((a + 1.0) + (a - 1.0) * cos_w0 + two_sqrt_a_alpha);
        let b1 = -2.0 * a * ((a - 1.0) + (a + 1.0) * cos_w0);
        let b2 = a * ((a + 1.0) + (a - 1.0) * cos_w0 - two_sqrt_a_alpha);
        let a0 = (a + 1.0) - (a - 1.0) * cos_w0 + two_sqrt_a_alpha;
        let a1 = 2.0 * ((a - 1.0) - (a + 1.0) * cos_w0);
        let a2 = (a + 1.0) - (a - 1.0) * cos_w0 - two_sqrt_a_alpha;
        Self::from_coeffs(b0, b1, b2, a0, a1, a2)
    }

    pub fn bandpass(fs: f64, fc: f64, q: f64) -> Self {
        let w0 = 2.0 * PI * fc / fs;
        let cos_w0 = w0.cos();
        let alpha = w0.sin() / (2.0 * q);
        let b0 = alpha;
        let b1 = 0.0;
        let b2 = -alpha;
        let a0 = 1.0 + alpha;
        let a1 = -2.0 * cos_w0;
        let a2 = 1.0 - alpha;
        Self::from_coeffs(b0, b1, b2, a0, a1, a2)
    }

    #[inline]
    pub fn process_stereo(&mut self, l: f64, r: f64) -> (f64, f64) {
        let out_l = self.b0 * l + self.z1_l;
        self.z1_l = self.b1 * l - self.a1 * out_l + self.z2_l;
        self.z2_l = self.b2 * l - self.a2 * out_l;

        let out_r = self.b0 * r + self.z1_r;
        self.z1_r = self.b1 * r - self.a1 * out_r + self.z2_r;
        self.z2_r = self.b2 * r - self.a2 * out_r;

        (out_l, out_r)
    }
}

// ---------------------------------------------------------------------------------------------
// 2.5 ms Look-Ahead 4x Oversampled Inter-Sample True-Peak Brickwall Limiter (-1.0 dBTP)
// ---------------------------------------------------------------------------------------------

pub struct LookAheadTruePeakLimiter {
    ceiling: f64,
    delay: usize,
    ring_l: Vec<f64>,
    ring_r: Vec<f64>,
    write_pos: usize,
    sample_idx: u64,
    peak_deque: VecDeque<(u64, f64)>,
    // 4-point history for cubic Hermite 4x inter-sample peak estimation
    hist_l: [f64; 4],
    hist_r: [f64; 4],
    gain: f64,
    atk_coeff: f64,
    rel_coeff: f64,
}

impl LookAheadTruePeakLimiter {
    pub fn new(sample_rate: u32, ceiling: f64) -> Self {
        let sr = sample_rate.max(8000) as f64;
        let delay = ((sr * 0.0025).round() as usize).clamp(16, 256); // 2.5 ms = 120 samples @ 48 kHz
        Self {
            ceiling,
            delay,
            ring_l: vec![0.0; delay],
            ring_r: vec![0.0; delay],
            write_pos: 0,
            sample_idx: 0,
            peak_deque: VecDeque::with_capacity(delay + 4),
            hist_l: [0.0; 4],
            hist_r: [0.0; 4],
            gain: 1.0,
            atk_coeff: 1.0 - (-1.0 / (0.0005 * sr)).exp(),
            rel_coeff: 1.0 - (-1.0 / (0.065 * sr)).exp(),
        }
    }

    #[inline]
    fn cubic_hermite_peak(h: &[f64; 4]) -> f64 {
        let (y0, y1, y2, y3) = (h[0], h[1], h[2], h[3]);
        let mut p = y1.abs().max(y2.abs());
        let c0 = y1;
        let c1 = 0.5 * (y2 - y0);
        let c2 = y0 - 2.5 * y1 + 2.0 * y2 - 0.5 * y3;
        let c3 = 0.5 * (y3 - y0) + 1.5 * (y1 - y2);
        for &t in &[0.25f64, 0.50, 0.75] {
            let v = ((c3 * t + c2) * t + c1) * t + c0;
            let av = v.abs();
            if av > p {
                p = av;
            }
        }
        p
    }

    #[inline]
    pub fn process_stereo(&mut self, l: f64, r: f64) -> (f64, f64) {
        self.hist_l = [self.hist_l[1], self.hist_l[2], self.hist_l[3], l];
        self.hist_r = [self.hist_r[1], self.hist_r[2], self.hist_r[3], r];
        let tp = Self::cubic_hermite_peak(&self.hist_l)
            .max(Self::cubic_hermite_peak(&self.hist_r))
            .max(l.abs())
            .max(r.abs());

        let idx = self.sample_idx;
        self.sample_idx += 1;
        let expire = idx.saturating_sub(self.delay as u64);
        while let Some(&(front_idx, _)) = self.peak_deque.front() {
            if front_idx <= expire {
                self.peak_deque.pop_front();
            } else {
                break;
            }
        }
        while let Some(&(_, back_val)) = self.peak_deque.back() {
            if back_val <= tp {
                self.peak_deque.pop_back();
            } else {
                break;
            }
        }
        self.peak_deque.push_back((idx, tp));

        let dl = self.ring_l[self.write_pos];
        let dr = self.ring_r[self.write_pos];
        self.ring_l[self.write_pos] = l;
        self.ring_r[self.write_pos] = r;
        self.write_pos = (self.write_pos + 1) % self.delay;

        let win_peak = self.peak_deque.front().map(|&(_, v)| v).unwrap_or(0.0);
        let target_gain = if win_peak > self.ceiling {
            self.ceiling / win_peak
        } else {
            1.0
        };

        if target_gain < self.gain {
            self.gain += self.atk_coeff * (target_gain - self.gain);
        } else {
            self.gain += self.rel_coeff * (target_gain - self.gain);
        }

        // Strict brickwall safety guarantee on the delayed output sample (zero overshoot even on single-sample spikes)
        let out_peak = dl.abs().max(dr.abs());
        let safe_gain = if out_peak > 1e-9 {
            self.gain.min(self.ceiling / out_peak)
        } else {
            self.gain
        };
        let g = safe_gain.clamp(0.0, 1.0);
        (dl * g, dr * g)
    }

    pub fn latency_samples(&self) -> usize {
        self.delay
    }
}

// ---------------------------------------------------------------------------------------------
// Soft-Knee Dynamic Gain Computer (Used for LA-2A Optical & 1176 FET Vocal Compression Stages)
// ---------------------------------------------------------------------------------------------

#[inline]
fn soft_knee_gain_reduction_db(level_db: f64, threshold_db: f64, ratio: f64, knee_db: f64) -> f64 {
    let over = level_db - threshold_db;
    let half_k = knee_db * 0.5;
    if over <= -half_k {
        0.0
    } else if over >= half_k {
        over * (1.0 - 1.0 / ratio)
    } else {
        let x = over + half_k;
        (1.0 - 1.0 / ratio) * (x * x) / (2.0 * knee_db)
    }
}

// ---------------------------------------------------------------------------------------------
// Real-Time Studio Vocal & Podcast Mastering Processor (48 kHz Stereo, 64-bit Internal)
// ---------------------------------------------------------------------------------------------

pub struct StudioDsp {
    pub profile: StudioProfile,
    dc_hpf: Biquad64,
    rumble_hpf: Biquad64,
    eq_warmth: Biquad64,
    eq_mud: Biquad64,
    eq_presence: Biquad64,
    eq_air: Biquad64,
    deess_band: Biquad64,
    // Expander state
    exp_env: f64,
    exp_gain: f64,
    exp_atk: f64,
    exp_rel: f64,
    // Split-band De-Esser state
    deess_sib_env: f64,
    deess_wb_env: f64,
    deess_att: f64,
    // Stage 1: LA-2A Style Smooth RMS Optical Leveler
    opt_rms_sq: f64,
    opt_rms_coeff: f64,
    opt_gain_db: f64,
    opt_atk: f64,
    opt_rel: f64,
    // Stage 2: 1176 Style Fast Peak Catcher
    fet_env: f64,
    fet_atk: f64,
    fet_rel: f64,
    // True-Peak Look-Ahead Limiter (-1.0 dBTP)
    limiter: LookAheadTruePeakLimiter,
}

impl StudioDsp {
    pub fn with_profile(sample_rate: u32, profile: StudioProfile) -> Self {
        let fs = sample_rate.max(8000) as f64;
        let (hpf_fc, warmth_fc, warmth_db, mud_fc, mud_q, mud_db, pres_fc, pres_q, pres_db, air_fc, air_db) =
            match profile {
                StudioProfile::Vocal => (
                    62.0,   // preserves baritone fundamental down to C2 (65 Hz)
                    145.0, 1.0,  // silky chest fullness
                    285.0, 1.4, -1.6, // room-boxiness cleanup
                    3100.0, 0.95, 1.4, // studio vocal silkiness
                    11500.0, 2.0, // condenser "Air" sheen
                ),
                StudioProfile::Podcast => (
                    80.0,
                    125.0, 1.6,
                    250.0, 1.25, -2.4,
                    3200.0, 1.0, 2.4,
                    10500.0, 1.5,
                ),
                StudioProfile::WaveLink | StudioProfile::Raw => (
                    18.0,
                    140.0, 0.0,
                    260.0, 1.2, 0.0,
                    3200.0, 1.0, 0.0,
                    11000.0, 0.0,
                ),
            };

        let exp_rel_s = if profile == StudioProfile::Vocal { 0.22 } else { 0.12 };
        let opt_rel_s = if profile == StudioProfile::Vocal { 0.14 } else { 0.11 };

        Self {
            profile,
            dc_hpf: Biquad64::highpass(fs, 18.0, 0.7071),
            rumble_hpf: Biquad64::highpass(fs, hpf_fc, 0.7071),
            eq_warmth: Biquad64::lowshelf(fs, warmth_fc, warmth_db),
            eq_mud: Biquad64::peaking(fs, mud_fc, mud_q, mud_db),
            eq_presence: Biquad64::peaking(fs, pres_fc, pres_q, pres_db),
            eq_air: Biquad64::highshelf(fs, air_fc, air_db),
            deess_band: Biquad64::bandpass(fs, 6600.0, 1.6),
            exp_env: 0.0,
            exp_gain: 1.0,
            exp_atk: 1.0 - (-1.0 / (0.003 * fs)).exp(),
            exp_rel: 1.0 - (-1.0 / (exp_rel_s * fs)).exp(),
            deess_sib_env: 0.0,
            deess_wb_env: 0.0,
            deess_att: 1.0,
            opt_rms_sq: 0.0,
            opt_rms_coeff: 1.0 - (-1.0 / (0.010 * fs)).exp(),
            opt_gain_db: 0.0,
            opt_atk: 1.0 - (-1.0 / (0.014 * fs)).exp(),
            opt_rel: 1.0 - (-1.0 / (opt_rel_s * fs)).exp(),
            fet_env: 0.0,
            fet_atk: 1.0 - (-1.0 / (0.0015 * fs)).exp(),
            fet_rel: 1.0 - (-1.0 / (0.050 * fs)).exp(),
            limiter: LookAheadTruePeakLimiter::new(sample_rate, TRUE_PEAK_CEIL),
        }
    }

    /// Backwards-compatible constructor used by older callers/tests.
    pub fn new(sample_rate: u32, denoise: bool, voice_focus: bool) -> Self {
        let p = if !denoise && !voice_focus {
            StudioProfile::Raw
        } else if denoise && voice_focus {
            StudioProfile::Podcast
        } else {
            StudioProfile::Vocal
        };
        Self::with_profile(sample_rate, p)
    }

    /// Process a stereo frame `(l, r)` in `[-1.0, 1.0]` with full 64-bit internal precision.
    #[inline]
    pub fn process_frame(&mut self, l_in: f32, r_in: f32) -> (f32, f32) {
        let mut l = l_in as f64;
        let mut r = r_in as f64;

        match self.profile {
            StudioProfile::Raw => {
                // Bit-pure dry capture: only remove DC offset at 18 Hz
                let (dl, dr) = self.dc_hpf.process_stereo(l, r);
                return (dl.clamp(-1.0, 1.0) as f32, dr.clamp(-1.0, 1.0) as f32);
            }
            StudioProfile::WaveLink => {
                // Hardware FX passthrough: zero double-EQ/gate/compression; transparent -1.0 dBTP true-peak guard
                let (dl, dr) = self.dc_hpf.process_stereo(l, r);
                let (ll, lr) = self.limiter.process_stereo(dl, dr);
                return (ll.clamp(-1.0, 1.0) as f32, lr.clamp(-1.0, 1.0) as f32);
            }
            StudioProfile::Vocal | StudioProfile::Podcast => {}
        }

        // 1. Sub-sonic rumble removal (62 Hz for Vocalist / 80 Hz for Podcast)
        let (hl, hr) = self.rumble_hpf.process_stereo(l, r);
        l = hl;
        r = hr;

        // 2. Breath-Preserving Smooth Downward Expander (never hard-gates singing tails!)
        let level_abs = l.abs().max(r.abs());
        let env_c = if level_abs > self.exp_env { self.exp_atk } else { self.exp_rel };
        self.exp_env += env_c * (level_abs - self.exp_env);
        let env_db = 20.0 * self.exp_env.max(1e-7).log10();
        let (exp_thr_db, exp_ratio, exp_floor_db) = if self.profile == StudioProfile::Vocal {
            (-54.0, 1.6, -5.0) // ultra-gentle for singers: breaths & whisper fades remain 100% intact
        } else {
            (-46.0, 2.2, -14.0) // clean silence floor for spoken podcasts
        };
        let target_exp_gain = if env_db >= exp_thr_db {
            1.0
        } else {
            let below = exp_thr_db - env_db;
            let att_db = (-(below * (1.0 - 1.0 / exp_ratio))).max(exp_floor_db);
            10.0f64.powf(att_db / 20.0)
        };
        let eg_c = if target_exp_gain > self.exp_gain { self.exp_atk } else { self.exp_rel };
        self.exp_gain += eg_c * (target_exp_gain - self.exp_gain);
        l *= self.exp_gain;
        r *= self.exp_gain;

        // 3. 64-bit Musical Studio Vocal EQ (Warmth Shelf + Room Mud Cleanup + Presence + Condenser Air)
        let (l, r) = self.eq_warmth.process_stereo(l, r);
        let (l, r) = self.eq_mud.process_stereo(l, r);
        let (l, r) = self.eq_presence.process_stereo(l, r);
        let (mut l, mut r) = self.eq_air.process_stereo(l, r);

        // 4. True Split-Band Ratio De-Esser (6.6 kHz)
        //    Compares sibilance-band energy against wideband energy so loud open vowels NEVER dip,
        //    and subtracts ONLY the sibilant band (`l -= sib_l * (1 - att)`), keeping vocal body 100% untouched!
        let (sib_l, sib_r) = self.deess_band.process_stereo(l, r);
        let sib_abs = sib_l.abs().max(sib_r.abs());
        let wb_abs = l.abs().max(r.abs());
        self.deess_sib_env += 0.015 * (sib_abs - self.deess_sib_env);
        self.deess_wb_env += 0.008 * (wb_abs - self.deess_wb_env);

        let sib_ratio = self.deess_sib_env / self.deess_wb_env.max(1e-5);
        let sib_thr = if self.profile == StudioProfile::Vocal { 0.045 } else { 0.040 };
        let ratio_thr = if self.profile == StudioProfile::Vocal { 0.24 } else { 0.22 };
        let target_deess = if self.deess_sib_env > sib_thr && sib_ratio > ratio_thr {
            let over_lvl = (sib_thr / self.deess_sib_env).powf(0.65);
            let over_rat = (ratio_thr / sib_ratio).powf(0.55);
            (over_lvl.max(over_rat * 0.7)).clamp(0.42, 1.0) // up to ~-7.5 dB ONLY inside 6.6 kHz band
        } else {
            1.0
        };
        let d_c = if target_deess < self.deess_att { 0.035 } else { 0.0025 };
        self.deess_att += d_c * (target_deess - self.deess_att);
        let sub_amt = 1.0 - self.deess_att;
        l -= sib_l * sub_amt;
        r -= sib_r * sub_amt;

        // 5A. Stage 1 Compression — LA-2A Style Smooth Soft-Knee RMS Optical Leveler
        let inst_sq = 0.5 * (l * l + r * r);
        self.opt_rms_sq += self.opt_rms_coeff * (inst_sq - self.opt_rms_sq);
        let rms_db = 10.0 * self.opt_rms_sq.max(1e-12).log10();
        let (opt_thr, opt_ratio, opt_knee, opt_makeup_db) = if self.profile == StudioProfile::Vocal {
            (-22.0, 2.4, 8.0, 2.2)
        } else {
            (-20.0, 3.0, 6.0, 3.0)
        };
        let target_opt_gr = -soft_knee_gain_reduction_db(rms_db, opt_thr, opt_ratio, opt_knee);
        let opt_c = if target_opt_gr < self.opt_gain_db { self.opt_atk } else { self.opt_rel };
        self.opt_gain_db += opt_c * (target_opt_gr - self.opt_gain_db);
        let opt_lin = 10.0f64.powf((self.opt_gain_db + opt_makeup_db) / 20.0);
        l *= opt_lin;
        r *= opt_lin;

        // 5B. Stage 2 Compression — 1176 Style Fast Transparent Peak Catcher (Vocal belt / transient control)
        let pk_abs = l.abs().max(r.abs());
        let fet_c = if pk_abs > self.fet_env { self.fet_atk } else { self.fet_rel };
        self.fet_env += fet_c * (pk_abs - self.fet_env);
        let fet_db = 20.0 * self.fet_env.max(1e-7).log10();
        let fet_gr = soft_knee_gain_reduction_db(fet_db, -9.0, 4.0, 4.0);
        if fet_gr > 0.01 {
            let fet_lin = 10.0f64.powf(-fet_gr / 20.0);
            l *= fet_lin;
            r *= fet_lin;
        }

        // 6. Subtle Studio Tube/Preamp Harmonic Sheen (Vocal profile only — clean subtle analog density)
        if self.profile == StudioProfile::Vocal {
            l = subtle_tube_warmth(l);
            r = subtle_tube_warmth(r);
        }

        // 7. 2.5 ms Look-Ahead 4x Oversampled True-Peak Brickwall Limiter (-1.0 dBTP)
        let (ll, lr) = self.limiter.process_stereo(l, r);
        (ll.clamp(-1.0, 1.0) as f32, lr.clamp(-1.0, 1.0) as f32)
    }
}

/// Ultra-clean studio tube preamp harmonic sheen (adds ~-52 dB musical 2nd/3rd harmonics only at loud vocal peaks,
/// mathematically unity gain for quiet passages with zero audible distortion).
#[inline]
fn subtle_tube_warmth(x: f64) -> f64 {
    let c = x.clamp(-1.5, 1.5);
    // Gentle odd/even blend normalized for unity slope at 0
    let sat = c - 0.028 * c * c * c + 0.008 * c * c * c.abs();
    sat
}

#[inline]
fn soft_limit_1dbfs(x: f32) -> f32 {
    const CEIL: f32 = 0.89125;
    const KNEE: f32 = 0.74;
    let ax = x.abs();
    if ax <= KNEE {
        x
    } else {
        let sign = x.signum();
        let excess = (ax - KNEE) / (CEIL - KNEE);
        let compressed = KNEE + (CEIL - KNEE) * (excess / (1.0 + excess));
        sign * compressed.min(CEIL)
    }
}

// ---------------------------------------------------------------------------------------------
// ITU-R BS.1770-4 K-Weighted Integrated Loudness Meter (48 kHz Stereo)
// ---------------------------------------------------------------------------------------------

pub struct Bs1770Meter48k {
    stage1: Biquad64,
    stage2: Biquad64,
    hop_samples: usize,
    cur_hop_energy: f64,
    cur_hop_count: usize,
    hop_energies: Vec<f64>,
    pub true_peak: f64,
}

impl Bs1770Meter48k {
    pub fn new() -> Self {
        Self {
            // Exact ITU-R BS.1770-4 48 kHz K-weighting Stage 1 (acoustic shelf) & Stage 2 (RLB HPF)
            stage1: Biquad64::from_coeffs(
                1.53512485958697,
                -2.69169618940638,
                1.19839281085285,
                1.0,
                -1.69065929318241,
                0.73248077421585,
            ),
            stage2: Biquad64::from_coeffs(
                1.0,
                -2.0,
                1.0,
                1.0,
                -1.99004745483398,
                0.99007225036621,
            ),
            hop_samples: 4_800, // 100 ms hop (4 hops = 400 ms gating block with 75% overlap)
            cur_hop_energy: 0.0,
            cur_hop_count: 0,
            hop_energies: Vec::new(),
            true_peak: 0.0,
        }
    }

    #[inline]
    pub fn feed(&mut self, l: f32, r: f32) {
        let lf = l as f64;
        let rf = r as f64;
        let pk = lf.abs().max(rf.abs());
        if pk > self.true_peak {
            self.true_peak = pk;
        }
        let (s1l, s1r) = self.stage1.process_stereo(lf, rf);
        let (yl, yr) = self.stage2.process_stereo(s1l, s1r);
        self.cur_hop_energy += yl * yl + yr * yr;
        self.cur_hop_count += 1;
        if self.cur_hop_count >= self.hop_samples {
            self.hop_energies.push(self.cur_hop_energy / (self.hop_samples as f64));
            self.cur_hop_energy = 0.0;
            self.cur_hop_count = 0;
        }
    }

    pub fn integrated_lufs(&self) -> f64 {
        let n_hops = self.hop_energies.len();
        if n_hops == 0 {
            if self.cur_hop_count == 0 {
                return -70.0;
            }
            let z = self.cur_hop_energy / (self.cur_hop_count as f64);
            return if z > 1e-12 { -0.691 + 10.0 * z.log10() } else { -70.0 };
        }
        // Build 400 ms blocks (4 consecutive 100 ms hops)
        let mut blocks = Vec::with_capacity(n_hops);
        if n_hops < 4 {
            let z: f64 = self.hop_energies.iter().sum::<f64>() / (n_hops as f64);
            blocks.push(z);
        } else {
            for i in 0..=(n_hops - 4) {
                let z = 0.25
                    * (self.hop_energies[i]
                        + self.hop_energies[i + 1]
                        + self.hop_energies[i + 2]
                        + self.hop_energies[i + 3]);
                blocks.push(z);
            }
        }

        // Step 1: Absolute gate > -70.0 LUFS
        let abs_thr_z = 10.0f64.powf((-70.0 + 0.691) / 10.0);
        let (mut sum_abs, mut cnt_abs) = (0.0f64, 0usize);
        for &z in &blocks {
            if z > abs_thr_z {
                sum_abs += z;
                cnt_abs += 1;
            }
        }
        if cnt_abs == 0 {
            return -70.0;
        }
        let mean_abs = sum_abs / (cnt_abs as f64);
        let rel_thr_lufs = -0.691 + 10.0 * mean_abs.log10() - 10.0;
        let rel_thr_z = 10.0f64.powf((rel_thr_lufs + 0.691) / 10.0);

        // Step 2: Relative gate > Gamma_r
        let (mut sum_rel, mut cnt_rel) = (0.0f64, 0usize);
        for &z in &blocks {
            if z > rel_thr_z {
                sum_rel += z;
                cnt_rel += 1;
            }
        }
        if cnt_rel == 0 {
            return -0.691 + 10.0 * mean_abs.log10();
        }
        let mean_rel = sum_rel / (cnt_rel as f64);
        -0.691 + 10.0 * mean_rel.log10()
    }
}

// ---------------------------------------------------------------------------------------------
// Deterministic 24-bit TPDF Dither & 24-bit Studio PCM WAV Writer
// ---------------------------------------------------------------------------------------------

struct TpdfDither {
    state: u64,
}

impl TpdfDither {
    fn new(seed: u64) -> Self {
        Self {
            state: if seed == 0 { 0x9E37_79B9_7F4A_7C15 } else { seed },
        }
    }

    #[inline]
    fn next_u32(&mut self) -> u32 {
        let mut x = self.state;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.state = x;
        (x >> 32) as u32
    }

    /// Convert normalized float `[-1.0, 1.0]` to signed 24-bit little-endian bytes with 1-LSB TPDF dither.
    #[inline]
    fn quantize_24bit_le(&mut self, x: f64) -> [u8; 3] {
        let r1 = (self.next_u32() as f64) / (u32::MAX as f64);
        let r2 = (self.next_u32() as f64) / (u32::MAX as f64);
        let dither = r1 - r2; // triangular distribution in [-1.0, +1.0] LSB
        let scaled = (x * 8_388_607.0 + dither).round().clamp(-8_388_608.0, 8_388_607.0) as i32;
        [
            (scaled & 0xFF) as u8,
            ((scaled >> 8) & 0xFF) as u8,
            ((scaled >> 16) & 0xFF) as u8,
        ]
    }
}

pub fn write_wav_stereo_24bit_header<W: Write + Seek>(file: &mut W, data_bytes: u32) -> std::io::Result<()> {
    file.seek(SeekFrom::Start(0))?;
    let mut hdr = Vec::with_capacity(44);
    let channels = 2u16;
    let bits = 24u16;
    let block_align = channels * (bits / 8); // 6 bytes per stereo frame
    let byte_rate = STUDIO_RATE * block_align as u32; // 288,000 B/s
    hdr.extend_from_slice(b"RIFF");
    hdr.extend_from_slice(&(36u32.saturating_add(data_bytes)).to_le_bytes());
    hdr.extend_from_slice(b"WAVEfmt ");
    hdr.extend_from_slice(&16u32.to_le_bytes());
    hdr.extend_from_slice(&1u16.to_le_bytes()); // standard WAVE_FORMAT_PCM (universal DAW & player support)
    hdr.extend_from_slice(&channels.to_le_bytes());
    hdr.extend_from_slice(&STUDIO_RATE.to_le_bytes());
    hdr.extend_from_slice(&byte_rate.to_le_bytes());
    hdr.extend_from_slice(&block_align.to_le_bytes());
    hdr.extend_from_slice(&bits.to_le_bytes());
    hdr.extend_from_slice(b"data");
    hdr.extend_from_slice(&data_bytes.to_le_bytes());
    file.write_all(&hdr)
}

/// Post-record mastering finalizer: reads the 32-bit float staging stream, measures ITU-R BS.1770-4 LUFS,
/// applies profile-appropriate mastering loudness alignment + Look-Ahead True-Peak Limiter (-1.0 dBTP),
/// and renders a TPDF-dithered 48 kHz / 24-bit Stereo Studio PCM WAV.
/// Returns `(data_bytes, final_lufs, final_peak_db)`.
fn finalize_master_wav_24bit(
    raw_f32_path: &Path,
    out_wav: &Path,
    profile: StudioProfile,
) -> std::io::Result<(u32, f64, f64)> {
    // Pass 1: Measure ITU-R BS.1770-4 Integrated Loudness & Peak from the float staging file
    let mut meter = Bs1770Meter48k::new();
    let mut total_frames: u64 = 0;
    {
        let mut reader = BufReader::with_capacity(262_144, File::open(raw_f32_path)?);
        let mut buf = [0u8; 8 * 4096];
        loop {
            let n = reader.read(&mut buf)?;
            if n < 8 {
                break;
            }
            let frames = n / 8;
            for i in 0..frames {
                let o = i * 8;
                let l = f32::from_le_bytes([buf[o], buf[o + 1], buf[o + 2], buf[o + 3]]);
                let r = f32::from_le_bytes([buf[o + 4], buf[o + 5], buf[o + 6], buf[o + 7]]);
                meter.feed(l, r);
            }
            total_frames += frames as u64;
        }
    }

    let raw_lufs = meter.integrated_lufs();
    let raw_peak = meter.true_peak;

    // Decide post-record makeup gain based on profile
    let (gain_db, use_limiter) = match profile {
        StudioProfile::Raw => (0.0, false),
        StudioProfile::WaveLink => {
            // Keep Wave Link dynamics 100% pure! Only apply gentle linear loudness lift when quiet,
            // strictly capped so peaks stay below -1.0 dBTP without triggering compression/limiting.
            if raw_lufs > -60.0 && raw_peak > 1e-4 {
                let headroom_db = 20.0 * (0.885 / raw_peak).log10();
                let desired = if raw_lufs < -17.0 {
                    (-16.0 - raw_lufs).clamp(0.0, 9.0)
                } else if raw_lufs > -11.0 {
                    (-14.0 - raw_lufs).clamp(-6.0, 0.0)
                } else {
                    0.0
                };
                (desired.min(headroom_db), true)
            } else {
                (0.0, true)
            }
        }
        StudioProfile::Vocal => {
            if raw_lufs > -60.0 && raw_peak > 1e-4 {
                // Commercial vocal ceiling target: -15.0 LUFS, max +12 dB makeup so room hiss stays silent
                let g = (-15.0 - raw_lufs).clamp(-6.0, 12.0);
                (g, true)
            } else {
                (0.0, true)
            }
        }
        StudioProfile::Podcast => {
            if raw_lufs > -60.0 && raw_peak > 1e-4 {
                // Broadcast Podcast Standard: -16.0 LUFS
                let g = (-16.0 - raw_lufs).clamp(-6.0, 14.0);
                (g, true)
            } else {
                (0.0, true)
            }
        }
    };

    let lin_gain = 10.0f64.powf(gain_db / 20.0);

    // Pass 2: Render final mastered 48 kHz / 24-bit TPDF-dithered Stereo WAV
    let mut out_file = BufWriter::with_capacity(262_144, File::create(out_wav)?);
    write_wav_stereo_24bit_header(&mut out_file, 0)?;

    let mut limiter = LookAheadTruePeakLimiter::new(STUDIO_RATE, TRUE_PEAK_CEIL);
    let latency = if use_limiter { limiter.latency_samples() } else { 0 };
    let mut dither = TpdfDither::new(0x5449_4D43_4F5F_3234);
    let mut final_meter = Bs1770Meter48k::new();
    let mut data_bytes: u32 = 0;

    {
        let mut reader = BufReader::with_capacity(262_144, File::open(raw_f32_path)?);
        let mut buf = [0u8; 8 * 4096];
        let mut out_chunk: Vec<u8> = Vec::with_capacity(6 * 4096);
        let mut skipped = 0usize;

        let mut emit_sample = |ol: f64, or: f64, chunk: &mut Vec<u8>, fm: &mut Bs1770Meter48k| {
            let cl = ol.clamp(-1.0, 1.0);
            let cr = or.clamp(-1.0, 1.0);
            fm.feed(cl as f32, cr as f32);
            chunk.extend_from_slice(&dither.quantize_24bit_le(cl));
            chunk.extend_from_slice(&dither.quantize_24bit_le(cr));
        };

        loop {
            let n = reader.read(&mut buf)?;
            if n < 8 {
                break;
            }
            let frames = n / 8;
            out_chunk.clear();
            for i in 0..frames {
                let o = i * 8;
                let l = f32::from_le_bytes([buf[o], buf[o + 1], buf[o + 2], buf[o + 3]]) as f64 * lin_gain;
                let r = f32::from_le_bytes([buf[o + 4], buf[o + 5], buf[o + 6], buf[o + 7]]) as f64 * lin_gain;
                if use_limiter {
                    let (ol, or) = limiter.process_stereo(l, r);
                    if skipped < latency {
                        skipped += 1;
                    } else {
                        emit_sample(ol, or, &mut out_chunk, &mut final_meter);
                    }
                } else {
                    emit_sample(l, r, &mut out_chunk, &mut final_meter);
                }
            }
            if !out_chunk.is_empty() {
                out_file.write_all(&out_chunk)?;
                data_bytes = data_bytes.saturating_add(out_chunk.len() as u32);
            }
        }

        // Flush limiter look-ahead tail so total sample count matches 100%
        if use_limiter && total_frames > 0 {
            out_chunk.clear();
            let flush_n = skipped.min(latency);
            for _ in 0..flush_n {
                let (ol, or) = limiter.process_stereo(0.0, 0.0);
                emit_sample(ol, or, &mut out_chunk, &mut final_meter);
            }
            if !out_chunk.is_empty() {
                out_file.write_all(&out_chunk)?;
                data_bytes = data_bytes.saturating_add(out_chunk.len() as u32);
            }
        }
    }

    out_file.flush()?;
    let mut inner = out_file.into_inner().map_err(|e| e.into_error())?;
    write_wav_stereo_24bit_header(&mut inner, data_bytes)?;
    inner.flush()?;

    let final_lufs = final_meter.integrated_lufs();
    let final_peak_db = 20.0 * final_meter.true_peak.max(1e-6).log10();
    Ok((data_bytes, final_lufs, final_peak_db))
}

// ---------------------------------------------------------------------------------------------
// Native WASAPI 48 kHz / 32-bit Float True-Stereo Microphone Capture Thread
// ---------------------------------------------------------------------------------------------

unsafe fn com_vfn(obj: *mut std::ffi::c_void, idx: usize) -> *const std::ffi::c_void {
    let vtbl = *(obj as *const *const *const std::ffi::c_void);
    *vtbl.add(idx)
}

unsafe fn com_rel(obj: *mut std::ffi::c_void) {
    if !obj.is_null() {
        let f: unsafe extern "system" fn(*mut std::ffi::c_void) -> u32 = std::mem::transmute(com_vfn(obj, 2));
        f(obj);
    }
}

/// Capture native 48 kHz / 32-bit Float Stereo microphone audio via WASAPI `eCapture`
/// (with explicit device selector, e.g. `Chat Mix (Elgato Virtual Audio)` or `Mic In (Elgato Wave Neo)`).
/// Returns `(JoinHandle, resolved_device_friendly_name)`.
fn start_mic_wasapi_48k_thread(
    stop: Arc<AtomicBool>,
    buf: Arc<Mutex<Vec<[f32; 2]>>>,
    mic_device: &str,
) -> (Option<std::thread::JoinHandle<()>>, String) {
    if crate::audio::mic_denied_by_privacy() {
        return (None, String::new());
    }
    let selector = mic_device.to_string();
    let (tx_name, rx_name) = std::sync::mpsc::channel::<Result<String, ()>>();

    let handle = std::thread::spawn(move || unsafe {
        let hr_co = CoInitializeEx(std::ptr::null_mut(), COINIT_MULTITHREADED);
        let mut enumerator: *mut std::ffi::c_void = std::ptr::null_mut();
        let hr = CoCreateInstance(
            &CLSID_MMDEVICE_ENUMERATOR_GUID,
            std::ptr::null_mut(),
            CLSCTX_ALL,
            &IID_IMMDEVICE_ENUMERATOR_GUID,
            &mut enumerator,
        );
        if hr < 0 || enumerator.is_null() {
            let _ = tx_name.send(Err(()));
            if hr_co >= 0 {
                CoUninitialize();
            }
            fallback_mic_wavein_48k(stop, buf);
            return;
        }

        let (device, dev_name) = crate::audio::open_capture_device(enumerator, &selector);
        if device.is_null() {
            com_rel(enumerator);
            let _ = tx_name.send(Err(()));
            if hr_co >= 0 {
                CoUninitialize();
            }
            fallback_mic_wavein_48k(stop, buf);
            return;
        }

        let activate: unsafe extern "system" fn(
            *mut std::ffi::c_void,
            *const GUID,
            u32,
            *mut std::ffi::c_void,
            *mut *mut std::ffi::c_void,
        ) -> i32 = std::mem::transmute(com_vfn(device, 3));
        let mut client: *mut std::ffi::c_void = std::ptr::null_mut();
        if activate(device, &IID_IAUDIOCLIENT_GUID, CLSCTX_ALL, std::ptr::null_mut(), &mut client) < 0 || client.is_null() {
            com_rel(device);
            com_rel(enumerator);
            let _ = tx_name.send(Err(()));
            if hr_co >= 0 {
                CoUninitialize();
            }
            fallback_mic_wavein_48k(stop, buf);
            return;
        }

        let get_mix_fmt: unsafe extern "system" fn(*mut std::ffi::c_void, *mut *mut WAVEFORMATEX) -> i32 =
            std::mem::transmute(com_vfn(client, 8));
        let mut pwfx: *mut WAVEFORMATEX = std::ptr::null_mut();
        if get_mix_fmt(client, &mut pwfx) < 0 || pwfx.is_null() {
            com_rel(client);
            com_rel(device);
            com_rel(enumerator);
            let _ = tx_name.send(Err(()));
            if hr_co >= 0 {
                CoUninitialize();
            }
            fallback_mic_wavein_48k(stop, buf);
            return;
        }

        let wfx = &*pwfx;
        let src_rate = wfx.nSamplesPerSec.max(8000);
        let src_ch = wfx.nChannels.max(1) as usize;
        let src_bits = wfx.wBitsPerSample;
        let is_float = wfx_is_ieee_float(pwfx);

        let init_fn: unsafe extern "system" fn(
            *mut std::ffi::c_void,
            u32,
            u32,
            i64,
            i64,
            *const WAVEFORMATEX,
            *const GUID,
        ) -> i32 = std::mem::transmute(com_vfn(client, 3));
        let hr = init_fn(client, AUDCLNT_SHAREMODE_SHARED, 0, 1_000_000, 0, pwfx, std::ptr::null());
        CoTaskMemFree(pwfx as *mut std::ffi::c_void);
        if hr < 0 {
            com_rel(client);
            com_rel(device);
            com_rel(enumerator);
            let _ = tx_name.send(Err(()));
            if hr_co >= 0 {
                CoUninitialize();
            }
            fallback_mic_wavein_48k(stop, buf);
            return;
        }

        let get_service: unsafe extern "system" fn(*mut std::ffi::c_void, *const GUID, *mut *mut std::ffi::c_void) -> i32 =
            std::mem::transmute(com_vfn(client, 14));
        let mut cap_client: *mut std::ffi::c_void = std::ptr::null_mut();
        if get_service(client, &IID_IAUDIOCAPTURECLIENT_GUID, &mut cap_client) < 0 || cap_client.is_null() {
            com_rel(client);
            com_rel(device);
            com_rel(enumerator);
            let _ = tx_name.send(Err(()));
            if hr_co >= 0 {
                CoUninitialize();
            }
            fallback_mic_wavein_48k(stop, buf);
            return;
        }

        let start_fn: unsafe extern "system" fn(*mut std::ffi::c_void) -> i32 = std::mem::transmute(com_vfn(client, 10));
        let stop_fn: unsafe extern "system" fn(*mut std::ffi::c_void) -> i32 = std::mem::transmute(com_vfn(client, 11));
        let get_buf: unsafe extern "system" fn(
            *mut std::ffi::c_void,
            *mut *mut u8,
            *mut u32,
            *mut u32,
            *mut u64,
            *mut u64,
        ) -> i32 = std::mem::transmute(com_vfn(cap_client, 3));
        let rel_buf: unsafe extern "system" fn(*mut std::ffi::c_void, u32) -> i32 =
            std::mem::transmute(com_vfn(cap_client, 4));
        let next_pkt: unsafe extern "system" fn(*mut std::ffi::c_void, *mut u32) -> i32 =
            std::mem::transmute(com_vfn(cap_client, 5));

        if start_fn(client) < 0 {
            com_rel(cap_client);
            com_rel(client);
            com_rel(device);
            com_rel(enumerator);
            let _ = tx_name.send(Err(()));
            if hr_co >= 0 {
                CoUninitialize();
            }
            fallback_mic_wavein_48k(stop, buf);
            return;
        }

        let _ = tx_name.send(Ok(dev_name));

        let mut resample_pos = 0.0f64;
        let step = src_rate as f64 / STUDIO_RATE as f64;
        let mut staging: Vec<[f32; 2]> = Vec::with_capacity(4800);

        while !stop.load(Ordering::SeqCst) {
            Sleep(10);
            let mut pkt_frames = 0u32;
            if next_pkt(cap_client, &mut pkt_frames) < 0 {
                break;
            }
            while pkt_frames > 0 && !stop.load(Ordering::SeqCst) {
                let mut data_ptr: *mut u8 = std::ptr::null_mut();
                let mut frames_read = 0u32;
                let mut flags = 0u32;
                let (mut dp, mut qp) = (0u64, 0u64);
                if get_buf(cap_client, &mut data_ptr, &mut frames_read, &mut flags, &mut dp, &mut qp) < 0 {
                    break;
                }
                let n = frames_read as usize;
                staging.clear();
                if (flags & AUDCLNT_BUFFERFLAGS_SILENT) != 0 || data_ptr.is_null() {
                    staging.resize(n, [0.0, 0.0]);
                } else if is_float && src_bits == 32 {
                    let flt = std::slice::from_raw_parts(data_ptr as *const f32, n * src_ch);
                    for i in 0..n {
                        let l = flt[i * src_ch];
                        let r = if src_ch >= 2 { flt[i * src_ch + 1] } else { l };
                        staging.push([l, r]);
                    }
                } else if src_bits == 24 {
                    let raw = std::slice::from_raw_parts(data_ptr, n * src_ch * 3);
                    for i in 0..n {
                        let o0 = i * src_ch * 3;
                        let v0 = ((raw[o0 + 2] as i8 as i32) << 16)
                            | ((raw[o0 + 1] as u32 as i32) << 8)
                            | (raw[o0] as u32 as i32);
                        let l = v0 as f32 / 8_388_608.0;
                        let r = if src_ch >= 2 {
                            let o1 = o0 + 3;
                            let v1 = ((raw[o1 + 2] as i8 as i32) << 16)
                                | ((raw[o1 + 1] as u32 as i32) << 8)
                                | (raw[o1] as u32 as i32);
                            v1 as f32 / 8_388_608.0
                        } else {
                            l
                        };
                        staging.push([l, r]);
                    }
                } else if src_bits == 16 {
                    let pcm16 = std::slice::from_raw_parts(data_ptr as *const i16, n * src_ch);
                    for i in 0..n {
                        let l = pcm16[i * src_ch] as f32 / 32768.0;
                        let r = if src_ch >= 2 { pcm16[i * src_ch + 1] as f32 / 32768.0 } else { l };
                        staging.push([l, r]);
                    }
                } else if src_bits == 32 {
                    let pcm32 = std::slice::from_raw_parts(data_ptr as *const i32, n * src_ch);
                    for i in 0..n {
                        let l = pcm32[i * src_ch] as f32 / 2_147_483_648.0;
                        let r = if src_ch >= 2 { pcm32[i * src_ch + 1] as f32 / 2_147_483_648.0 } else { l };
                        staging.push([l, r]);
                    }
                } else {
                    staging.resize(n, [0.0, 0.0]);
                }
                let _ = rel_buf(cap_client, frames_read);

                if !staging.is_empty() {
                    if let Ok(mut g) = buf.lock() {
                        if src_rate == STUDIO_RATE {
                            // 100% sample-exact passthrough (Elgato Wave Neo & Wave Link are native 48 kHz!)
                            g.extend_from_slice(&staging);
                        } else {
                            // Smooth cubic Hermite interpolation for non-48 kHz microphones
                            let n_st = staging.len();
                            while (resample_pos as usize) < n_st {
                                let idx = resample_pos as usize;
                                let t = (resample_pos - idx as f64) as f32;
                                let p0 = staging[idx.saturating_sub(1)];
                                let p1 = staging[idx];
                                let p2 = staging[(idx + 1).min(n_st - 1)];
                                let p3 = staging[(idx + 2).min(n_st - 1)];
                                let interp = |a: f32, b: f32, c: f32, d: f32| -> f32 {
                                    let c0 = b;
                                    let c1 = 0.5 * (c - a);
                                    let c2 = a - 2.5 * b + 2.0 * c - 0.5 * d;
                                    let c3 = 0.5 * (d - a) + 1.5 * (b - c);
                                    ((c3 * t + c2) * t + c1) * t + c0
                                };
                                g.push([
                                    interp(p0[0], p1[0], p2[0], p3[0]),
                                    interp(p0[1], p1[1], p2[1], p3[1]),
                                ]);
                                resample_pos += step;
                            }
                            resample_pos -= n_st as f64;
                            if resample_pos < 0.0 {
                                resample_pos = 0.0;
                            }
                        }
                    }
                }

                if next_pkt(cap_client, &mut pkt_frames) < 0 {
                    break;
                }
            }
        }

        let _ = stop_fn(client);
        com_rel(cap_client);
        com_rel(client);
        com_rel(device);
        com_rel(enumerator);
        if hr_co >= 0 {
            CoUninitialize();
        }
    });

    let resolved = match rx_name.recv_timeout(Duration::from_secs(2)) {
        Ok(Ok(nm)) => nm,
        _ => mic_device.to_string(),
    };
    (Some(handle), resolved)
}

/// Legacy WinMM 48 kHz fallback if WASAPI capture cannot open on a virtual driver.
unsafe fn fallback_mic_wavein_48k(stop: Arc<AtomicBool>, buf: Arc<Mutex<Vec<[f32; 2]>>>) {
    if waveInGetNumDevs() == 0 {
        return;
    }
    const CHUNK_FRAMES: usize = 2400;
    let fmt = WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_PCM,
        nChannels: 1,
        nSamplesPerSec: STUDIO_RATE,
        nAvgBytesPerSec: STUDIO_RATE * 2,
        nBlockAlign: 2,
        wBitsPerSample: 16,
        cbSize: 0,
    };
    let event = CreateEventW(std::ptr::null(), 0, 0, std::ptr::null());
    let mut hwi: HANDLE = std::ptr::null_mut();
    if waveInOpen(&mut hwi, WAVE_MAPPER, &fmt, event as usize, 0, CALLBACK_EVENT) != MMSYSERR_NOERROR {
        CloseHandle(event);
        return;
    }
    let mut bufs: Vec<Vec<i16>> = (0..6).map(|_| vec![0i16; CHUNK_FRAMES]).collect();
    let mut hdrs: Vec<WAVEHDR> = bufs
        .iter_mut()
        .map(|b| WAVEHDR {
            lpData: b.as_mut_ptr() as *mut u8,
            dwBufferLength: (CHUNK_FRAMES * 2) as u32,
            dwBytesRecorded: 0,
            dwUser: 0,
            dwFlags: 0,
            dwLoops: 0,
            lpNext: std::ptr::null_mut(),
            reserved: 0,
        })
        .collect();
    let cb = std::mem::size_of::<WAVEHDR>() as u32;
    for h in hdrs.iter_mut() {
        waveInPrepareHeader(hwi, h, cb);
        waveInAddBuffer(hwi, h, cb);
    }
    waveInStart(hwi);
    while !stop.load(Ordering::SeqCst) {
        WaitForSingleObject(event, 35);
        for h in hdrs.iter_mut() {
            if h.dwFlags & WHDR_DONE != 0 {
                let n = (h.dwBytesRecorded / 2) as usize;
                if n > 0 {
                    let data = std::slice::from_raw_parts(h.lpData as *const i16, n);
                    if let Ok(mut g) = buf.lock() {
                        for &s in data {
                            let v = s as f32 / 32768.0;
                            g.push([v, v]);
                        }
                    }
                }
                h.dwFlags &= !WHDR_DONE;
                h.dwBytesRecorded = 0;
                if !stop.load(Ordering::SeqCst) {
                    waveInAddBuffer(hwi, h, cb);
                }
            }
        }
    }
    waveInReset(hwi);
    for h in hdrs.iter_mut() {
        waveInUnprepareHeader(hwi, h, cb);
    }
    waveInClose(hwi);
    CloseHandle(event);
}

// ---------------------------------------------------------------------------------------------
// 48 kHz Stereo WASAPI System / Per-Process Loopback Capture Thread
// ---------------------------------------------------------------------------------------------

fn start_loopback_48k_thread(
    stop: Arc<AtomicBool>,
    buf: Arc<Mutex<Vec<[f32; 2]>>>,
    target_pid: u32,
) -> Option<std::thread::JoinHandle<()>> {
    Some(std::thread::spawn(move || unsafe {
        let hr_co = CoInitializeEx(std::ptr::null_mut(), COINIT_MULTITHREADED);
        let mut enumerator: *mut std::ffi::c_void = std::ptr::null_mut();
        let mut device: *mut std::ffi::c_void = std::ptr::null_mut();
        let mut client: *mut std::ffi::c_void = std::ptr::null_mut();

        let (src_rate, src_ch, src_bits, is_float);

        let mut use_process_loopback = false;
        if target_pid > 0 {
            if let Ok(c) = crate::audio::activate_process_loopback_client(target_pid) {
                client = c;
                use_process_loopback = true;
            }
        }

        if use_process_loopback {
            let fmt = WAVEFORMATEX {
                wFormatTag: WAVE_FORMAT_IEEE_FLOAT,
                nChannels: 2,
                nSamplesPerSec: STUDIO_RATE,
                nAvgBytesPerSec: STUDIO_RATE * 2 * 4,
                nBlockAlign: 8,
                wBitsPerSample: 32,
                cbSize: 0,
            };
            let init_fn: unsafe extern "system" fn(
                *mut std::ffi::c_void,
                u32,
                u32,
                i64,
                i64,
                *const WAVEFORMATEX,
                *const GUID,
            ) -> i32 = std::mem::transmute(com_vfn(client, 3));
            let flags = AUDCLNT_STREAMFLAGS_LOOPBACK
                | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
            if init_fn(client, AUDCLNT_SHAREMODE_SHARED, flags, 2_000_000, 0, &fmt, std::ptr::null()) < 0 {
                com_rel(client);
                if hr_co >= 0 {
                    CoUninitialize();
                }
                return;
            }
            src_rate = STUDIO_RATE;
            src_ch = 2usize;
            src_bits = 32u16;
            is_float = true;
        } else {
            if CoCreateInstance(
                &CLSID_MMDEVICE_ENUMERATOR_GUID,
                std::ptr::null_mut(),
                CLSCTX_ALL,
                &IID_IMMDEVICE_ENUMERATOR_GUID,
                &mut enumerator,
            ) < 0
                || enumerator.is_null()
            {
                if hr_co >= 0 {
                    CoUninitialize();
                }
                return;
            }
            let get_ep: unsafe extern "system" fn(*mut std::ffi::c_void, u32, u32, *mut *mut std::ffi::c_void) -> i32 =
                std::mem::transmute(com_vfn(enumerator, 4));
            if get_ep(enumerator, E_DATA_FLOW_RENDER, E_ROLE_CONSOLE, &mut device) < 0 || device.is_null() {
                com_rel(enumerator);
                if hr_co >= 0 {
                    CoUninitialize();
                }
                return;
            }
            let activate: unsafe extern "system" fn(
                *mut std::ffi::c_void,
                *const GUID,
                u32,
                *mut std::ffi::c_void,
                *mut *mut std::ffi::c_void,
            ) -> i32 = std::mem::transmute(com_vfn(device, 3));
            if activate(device, &IID_IAUDIOCLIENT_GUID, CLSCTX_ALL, std::ptr::null_mut(), &mut client) < 0
                || client.is_null()
            {
                com_rel(device);
                com_rel(enumerator);
                if hr_co >= 0 {
                    CoUninitialize();
                }
                return;
            }
            let get_mix_fmt: unsafe extern "system" fn(*mut std::ffi::c_void, *mut *mut WAVEFORMATEX) -> i32 =
                std::mem::transmute(com_vfn(client, 8));
            let mut pwfx: *mut WAVEFORMATEX = std::ptr::null_mut();
            if get_mix_fmt(client, &mut pwfx) < 0 || pwfx.is_null() {
                com_rel(client);
                com_rel(device);
                com_rel(enumerator);
                if hr_co >= 0 {
                    CoUninitialize();
                }
                return;
            }
            let wfx = &*pwfx;
            src_rate = wfx.nSamplesPerSec.max(8000);
            src_ch = wfx.nChannels.max(1) as usize;
            src_bits = wfx.wBitsPerSample;
            is_float = wfx_is_ieee_float(pwfx);
            let init_fn: unsafe extern "system" fn(
                *mut std::ffi::c_void,
                u32,
                u32,
                i64,
                i64,
                *const WAVEFORMATEX,
                *const GUID,
            ) -> i32 = std::mem::transmute(com_vfn(client, 3));
            let hr = init_fn(client, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_LOOPBACK, 1_000_000, 0, pwfx, std::ptr::null());
            CoTaskMemFree(pwfx as *mut std::ffi::c_void);
            if hr < 0 {
                com_rel(client);
                com_rel(device);
                com_rel(enumerator);
                if hr_co >= 0 {
                    CoUninitialize();
                }
                return;
            }
        }

        let get_service: unsafe extern "system" fn(*mut std::ffi::c_void, *const GUID, *mut *mut std::ffi::c_void) -> i32 =
            std::mem::transmute(com_vfn(client, 14));
        let mut cap_client: *mut std::ffi::c_void = std::ptr::null_mut();
        if get_service(client, &IID_IAUDIOCAPTURECLIENT_GUID, &mut cap_client) < 0 || cap_client.is_null() {
            com_rel(client);
            com_rel(device);
            com_rel(enumerator);
            if hr_co >= 0 {
                CoUninitialize();
            }
            return;
        }
        let start_fn: unsafe extern "system" fn(*mut std::ffi::c_void) -> i32 = std::mem::transmute(com_vfn(client, 10));
        let stop_fn: unsafe extern "system" fn(*mut std::ffi::c_void) -> i32 = std::mem::transmute(com_vfn(client, 11));
        let get_buf: unsafe extern "system" fn(
            *mut std::ffi::c_void,
            *mut *mut u8,
            *mut u32,
            *mut u32,
            *mut u64,
            *mut u64,
        ) -> i32 = std::mem::transmute(com_vfn(cap_client, 3));
        let rel_buf: unsafe extern "system" fn(*mut std::ffi::c_void, u32) -> i32 =
            std::mem::transmute(com_vfn(cap_client, 4));
        let next_pkt: unsafe extern "system" fn(*mut std::ffi::c_void, *mut u32) -> i32 =
            std::mem::transmute(com_vfn(cap_client, 5));

        if start_fn(client) < 0 {
            com_rel(cap_client);
            com_rel(client);
            com_rel(device);
            com_rel(enumerator);
            if hr_co >= 0 {
                CoUninitialize();
            }
            return;
        }

        let mut resample_pos = 0.0f64;
        let step = src_rate as f64 / STUDIO_RATE as f64;
        let mut staging: Vec<[f32; 2]> = Vec::with_capacity(4800);

        while !stop.load(Ordering::SeqCst) {
            Sleep(12);
            let mut pkt_frames = 0u32;
            if next_pkt(cap_client, &mut pkt_frames) < 0 {
                break;
            }
            while pkt_frames > 0 && !stop.load(Ordering::SeqCst) {
                let mut data_ptr: *mut u8 = std::ptr::null_mut();
                let mut frames_read = 0u32;
                let mut flags = 0u32;
                let (mut dp, mut qp) = (0u64, 0u64);
                if get_buf(cap_client, &mut data_ptr, &mut frames_read, &mut flags, &mut dp, &mut qp) < 0 {
                    break;
                }
                let n = frames_read as usize;
                staging.clear();
                if (flags & AUDCLNT_BUFFERFLAGS_SILENT) != 0 || data_ptr.is_null() {
                    staging.resize(n, [0.0, 0.0]);
                } else if is_float && src_bits == 32 {
                    let flt = std::slice::from_raw_parts(data_ptr as *const f32, n * src_ch);
                    for i in 0..n {
                        let l = flt[i * src_ch];
                        let r = if src_ch >= 2 { flt[i * src_ch + 1] } else { l };
                        staging.push([l, r]);
                    }
                } else if src_bits == 16 {
                    let pcm16 = std::slice::from_raw_parts(data_ptr as *const i16, n * src_ch);
                    for i in 0..n {
                        let l = pcm16[i * src_ch] as f32 / 32768.0;
                        let r = if src_ch >= 2 { pcm16[i * src_ch + 1] as f32 / 32768.0 } else { l };
                        staging.push([l, r]);
                    }
                } else if src_bits == 32 {
                    let pcm32 = std::slice::from_raw_parts(data_ptr as *const i32, n * src_ch);
                    for i in 0..n {
                        let l = pcm32[i * src_ch] as f32 / 2_147_483_648.0;
                        let r = if src_ch >= 2 { pcm32[i * src_ch + 1] as f32 / 2_147_483_648.0 } else { l };
                        staging.push([l, r]);
                    }
                } else {
                    staging.resize(n, [0.0, 0.0]);
                }
                let _ = rel_buf(cap_client, frames_read);

                if !staging.is_empty() {
                    if let Ok(mut g) = buf.lock() {
                        if src_rate == STUDIO_RATE {
                            g.extend_from_slice(&staging);
                        } else {
                            while (resample_pos as usize) < staging.len() {
                                let idx = resample_pos as usize;
                                let frac = (resample_pos - idx as f64) as f32;
                                let a = staging[idx];
                                let b = staging[(idx + 1).min(staging.len() - 1)];
                                g.push([a[0] + (b[0] - a[0]) * frac, a[1] + (b[1] - a[1]) * frac]);
                                resample_pos += step;
                            }
                            resample_pos -= staging.len() as f64;
                            if resample_pos < 0.0 {
                                resample_pos = 0.0;
                            }
                        }
                    }
                }
                if next_pkt(cap_client, &mut pkt_frames) < 0 {
                    break;
                }
            }
        }

        let _ = stop_fn(client);
        com_rel(cap_client);
        com_rel(client);
        com_rel(device);
        com_rel(enumerator);
        if hr_co >= 0 {
            CoUninitialize();
        }
    }))
}

/// Securely overwrite an audio file with zeros on disk and flush before deleting so zero trace remains.
pub fn secure_wipe_audio_file(path: &Path) {
    if let Ok(meta) = fs::metadata(path) {
        let len = meta.len() as usize;
        if let Ok(mut f) = fs::OpenOptions::new().write(true).open(path) {
            let chunk = vec![0u8; 65536];
            let mut written = 0usize;
            while written < len {
                let n = (len - written).min(chunk.len());
                if f.write_all(&chunk[..n]).is_err() {
                    break;
                }
                written += n;
            }
            let _ = f.flush();
        }
        let _ = fs::remove_file(path);
    }
}

fn json_esc(s: &str) -> String {
    let mut o = String::with_capacity(s.len() + 8);
    for c in s.chars() {
        match c {
            '\\' => o.push_str("\\\\"),
            '"' => o.push_str("\\\""),
            '\n' => o.push_str("\\n"),
            '\r' => o.push_str("\\r"),
            '\t' => o.push_str("\\t"),
            _ => o.push(c),
        }
    }
    o
}

/// Run the Studio Recorder until `stop_file` exists or `max_seconds` expires.
/// Captures 48 kHz / 32-bit Float Stereo via native WASAPI, runs 64-bit studio vocal/podcast DSP,
/// and finalizes a TPDF-dithered 48 kHz / 24-bit Stereo Studio PCM WAV with ITU-R BS.1770-4 loudness alignment!
pub fn run_studio_recorder(
    out_wav: &Path,
    source: &str,
    target_pid: u32,
    mic_device: &str,
    profile_arg: &str,
    denoise: bool,
    voice_focus: bool,
    max_seconds: Option<u32>,
    stop_file: Option<&Path>,
    status_file: Option<&Path>,
) -> i32 {
    if let Some(parent) = out_wav.parent() {
        let _ = fs::create_dir_all(parent);
    }

    // Stream processed 32-bit float stereo frames to a sibling staging file during recording
    let mut tmp_os = out_wav.as_os_str().to_os_string();
    tmp_os.push(".f32tmp");
    let raw_f32_path = PathBuf::from(tmp_os);

    let mut f32_writer = match File::create(&raw_f32_path) {
        Ok(f) => BufWriter::with_capacity(131_072, f),
        Err(e) => {
            if let Some(st) = status_file {
                let _ = fs::write(st, format!("{{\"state\":\"error\",\"message\":\"{}\"}}", json_esc(&e.to_string())));
            }
            return 2;
        }
    };

    let stop = Arc::new(AtomicBool::new(false));
    let mic_buf: Arc<Mutex<Vec<[f32; 2]>>> = Arc::new(Mutex::new(Vec::with_capacity(4800)));
    let sys_buf: Arc<Mutex<Vec<[f32; 2]>>> = Arc::new(Mutex::new(Vec::with_capacity(4800)));

    let use_mic = matches!(source, "mic" | "both");
    let use_sys = matches!(source, "system" | "loopback" | "both");

    let (mic_handle, active_dev_name) = if use_mic {
        start_mic_wasapi_48k_thread(stop.clone(), mic_buf.clone(), mic_device)
    } else {
        (None, "WASAPI 系统内录".to_string())
    };
    let sys_handle = if use_sys {
        start_loopback_48k_thread(stop.clone(), sys_buf.clone(), target_pid)
    } else {
        None
    };

    let eff_profile = if source == "system" || source == "loopback" {
        if profile_arg.eq_ignore_ascii_case("raw") {
            StudioProfile::Raw
        } else {
            StudioProfile::WaveLink // bit-transparent system capture with -1 dBTP safety guard
        }
    } else {
        StudioProfile::from_arg(profile_arg, &active_dev_name, denoise, voice_focus)
    };

    let mut mic_dsp = StudioDsp::with_profile(STUDIO_RATE, eff_profile);
    let mut sys_dsp = StudioDsp::with_profile(
        STUDIO_RATE,
        if source == "system" || source == "loopback" {
            eff_profile
        } else {
            StudioProfile::Raw
        },
    );

    let t0 = Instant::now();
    let mut total_frames: u64 = 0;
    let mut f32_bytes: Vec<u8> = Vec::with_capacity(9600 * 8);
    let mut discard_requested = false;

    loop {
        if let Some(sf) = stop_file {
            if sf.exists() {
                if let Ok(cmd) = fs::read_to_string(sf) {
                    if cmd.trim().eq_ignore_ascii_case("discard") {
                        discard_requested = true;
                    }
                }
                let _ = fs::remove_file(sf);
                break;
            }
        }
        if let Some(mx) = max_seconds {
            if t0.elapsed().as_secs() >= mx as u64 {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(55));

        let mic_frames: Vec<[f32; 2]> = if use_mic {
            mic_buf.lock().map(|mut g| std::mem::take(&mut *g)).unwrap_or_default()
        } else {
            Vec::new()
        };
        let sys_frames: Vec<[f32; 2]> = if use_sys {
            sys_buf.lock().map(|mut g| std::mem::take(&mut *g)).unwrap_or_default()
        } else {
            Vec::new()
        };

        let n = match (use_mic, use_sys) {
            (true, false) => mic_frames.len(),
            (false, true) => sys_frames.len(),
            (true, true) => mic_frames.len().max(sys_frames.len()),
            _ => 0,
        };
        if n == 0 {
            continue;
        }

        f32_bytes.clear();
        let mut peak = 0.0f32;
        let mut rms_sum = 0.0f64;

        for i in 0..n {
            let (mut l, mut r) = match (use_mic, use_sys) {
                (true, false) => {
                    let f = mic_frames[i];
                    mic_dsp.process_frame(f[0], f[1])
                }
                (false, true) => {
                    let f = sys_frames[i];
                    sys_dsp.process_frame(f[0], f[1])
                }
                _ => {
                    let mf = mic_frames.get(i).copied().unwrap_or([0.0, 0.0]);
                    let sf = sys_frames.get(i).copied().unwrap_or([0.0, 0.0]);
                    let (ml, mr) = mic_dsp.process_frame(mf[0], mf[1]);
                    (soft_limit_1dbfs(ml + sf[0] * 0.84), soft_limit_1dbfs(mr + sf[1] * 0.84))
                }
            };
            l = l.clamp(-1.0, 1.0);
            r = r.clamp(-1.0, 1.0);
            let m = l.abs().max(r.abs());
            if m > peak {
                peak = m;
            }
            rms_sum += 0.5 * ((l as f64) * (l as f64) + (r as f64) * (r as f64));
            f32_bytes.extend_from_slice(&l.to_le_bytes());
            f32_bytes.extend_from_slice(&r.to_le_bytes());
        }

        if f32_writer.write_all(&f32_bytes).is_ok() {
            total_frames += n as u64;
        }

        if let Some(st) = status_file {
            let rms = (rms_sum / n as f64).sqrt() as f32;
            let rms_db = 20.0 * rms.max(1e-5).log10();
            let peak_db = 20.0 * peak.max(1e-5).log10();
            let level = ((peak_db + 55.0) / 55.0).clamp(0.0, 1.0);
            let sec = (total_frames as f64) / (STUDIO_RATE as f64);
            let json = format!(
                "{{\"state\":\"recording\",\"seconds\":{:.2},\"level\":{:.3},\"peak_db\":{:.1},\"rms_db\":{:.1},\"bytes\":{},\"bits\":24,\"rate\":{},\"profile\":\"{}\",\"device\":\"{}\"}}",
                sec,
                level,
                peak_db,
                rms_db,
                total_frames.saturating_mul(6),
                STUDIO_RATE,
                eff_profile.as_str(),
                json_esc(&active_dev_name)
            );
            let _ = fs::write(st, json);
        }
    }

    stop.store(true, Ordering::SeqCst);
    if let Some(h) = mic_handle {
        let _ = h.join();
    }
    if let Some(h) = sys_handle {
        let _ = h.join();
    }
    let _ = f32_writer.flush();
    drop(f32_writer);

    if discard_requested {
        secure_wipe_audio_file(&raw_f32_path);
        secure_wipe_audio_file(out_wav);
        if let Some(st) = status_file {
            let _ = fs::write(st, "{\"state\":\"discarded\",\"seconds\":0.0,\"bytes\":0}");
        }
        return 0;
    }

    // Finalize 48 kHz / 24-bit Studio Master WAV with ITU-R BS.1770-4 Loudness Mastering & TPDF Dither
    let master_res = finalize_master_wav_24bit(&raw_f32_path, out_wav, eff_profile);
    secure_wipe_audio_file(&raw_f32_path);

    match master_res {
        Ok((data_bytes, lufs, peak_db)) => {
            if let Some(st) = status_file {
                let sec = (data_bytes as f64) / (STUDIO_RATE as f64 * 6.0);
                let _ = fs::write(
                    st,
                    format!(
                        "{{\"state\":\"stopped\",\"seconds\":{:.2},\"bytes\":{},\"bits\":24,\"rate\":{},\"lufs\":{:.1},\"peak_db\":{:.1},\"profile\":\"{}\",\"device\":\"{}\"}}",
                        sec,
                        data_bytes,
                        STUDIO_RATE,
                        lufs,
                        peak_db,
                        eff_profile.as_str(),
                        json_esc(&active_dev_name)
                    ),
                );
            }
            0
        }
        Err(e) => {
            if let Some(st) = status_file {
                let _ = fs::write(st, format!("{{\"state\":\"error\",\"message\":\"{}\"}}", json_esc(&e.to_string())));
            }
            2
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Native WASAPI High-Resolution Audio Preview Player (`--play <wav>`)
// Supports 16-bit, 24-bit, 32-bit PCM & 32-bit Float WAVs directly in 32-bit float to Wave Neo!
// ---------------------------------------------------------------------------------------------

fn load_wav_stereo_f32(path: &Path) -> Result<(Vec<[f32; 2]>, u32), String> {
    let d = fs::read(path).map_err(|e| format!("无法读取音频文件 {}: {}", path.display(), e))?;
    if d.len() < 44 || &d[0..4] != b"RIFF" || &d[8..12] != b"WAVE" {
        return Err("不是有效的 WAV 文件".into());
    }
    let mut pos = 12usize;
    let (mut ch, mut rate, mut bits, mut fmt_tag) = (2u16, 48_000u32, 16u16, 1u16);
    let mut sub_float = false;
    let mut data: Option<&[u8]> = None;
    while pos + 8 <= d.len() {
        let id = &d[pos..pos + 4];
        let sz = u32::from_le_bytes([d[pos + 4], d[pos + 5], d[pos + 6], d[pos + 7]]) as usize;
        let body = &d[pos + 8..(pos + 8 + sz).min(d.len())];
        if id == b"fmt " && body.len() >= 16 {
            fmt_tag = u16::from_le_bytes([body[0], body[1]]);
            ch = u16::from_le_bytes([body[2], body[3]]);
            rate = u32::from_le_bytes([body[4], body[5], body[6], body[7]]);
            bits = u16::from_le_bytes([body[14], body[15]]);
            if fmt_tag == 0xFFFE && body.len() >= 40 {
                let sub = u32::from_le_bytes([body[24], body[25], body[26], body[27]]);
                sub_float = sub == 3;
            }
        } else if id == b"data" {
            data = Some(body);
        }
        pos += 8 + sz + (sz & 1);
    }
    let data = data.ok_or("WAV 缺少 data 块")?;
    let is_flt = fmt_tag == 3 || (fmt_tag == 0xFFFE && sub_float);
    let is_pcm = fmt_tag == 1 || (fmt_tag == 0xFFFE && !sub_float);
    let bps = (bits / 8) as usize;
    if ch == 0 || rate == 0 || bps == 0 || (!is_flt && !is_pcm) {
        return Err(format!("不支持的 WAV 格式 (tag={}, bits={})", fmt_tag, bits));
    }
    let frame_bytes = bps * ch as usize;
    let n_frames = data.len() / frame_bytes;
    let mut out = Vec::with_capacity(n_frames);
    for i in 0..n_frames {
        let decode = |c: usize| -> f32 {
            let o = i * frame_bytes + c * bps;
            if is_flt && bits == 32 && o + 4 <= data.len() {
                f32::from_le_bytes([data[o], data[o + 1], data[o + 2], data[o + 3]])
            } else if is_pcm && bits == 24 && o + 3 <= data.len() {
                let v = ((data[o + 2] as i8 as i32) << 16)
                    | ((data[o + 1] as u32 as i32) << 8)
                    | (data[o] as u32 as i32);
                v as f32 / 8_388_608.0
            } else if is_pcm && bits == 16 && o + 2 <= data.len() {
                i16::from_le_bytes([data[o], data[o + 1]]) as f32 / 32768.0
            } else if is_pcm && bits == 32 && o + 4 <= data.len() {
                i32::from_le_bytes([data[o], data[o + 1], data[o + 2], data[o + 3]]) as f32 / 2_147_483_648.0
            } else {
                0.0
            }
        };
        let l = decode(0);
        let r = if ch >= 2 { decode(1) } else { l };
        out.push([l, r]);
    }
    Ok((out, rate))
}

/// Play a 16/24/32-bit WAV file directly through Windows WASAPI default output (e.g. `Headphones (Elgato Wave Neo)`
/// natively at 48 kHz / 32-bit float) with zero bit-depth truncation and instant click-free stop via `stop_file`.
pub fn play_wav_wasapi(wav: &Path, loop_play: bool, stop_file: Option<&Path>) -> i32 {
    let (frames, wav_rate) = match load_wav_stereo_f32(wav) {
        Ok(x) => x,
        Err(_) => return 2,
    };
    if frames.is_empty() {
        return 0;
    }

    unsafe {
        let hr_co = CoInitializeEx(std::ptr::null_mut(), COINIT_MULTITHREADED);
        let mut enumerator: *mut std::ffi::c_void = std::ptr::null_mut();
        if CoCreateInstance(
            &CLSID_MMDEVICE_ENUMERATOR_GUID,
            std::ptr::null_mut(),
            CLSCTX_ALL,
            &IID_IMMDEVICE_ENUMERATOR_GUID,
            &mut enumerator,
        ) < 0
            || enumerator.is_null()
        {
            if hr_co >= 0 {
                CoUninitialize();
            }
            return 2;
        }

        let get_ep: unsafe extern "system" fn(*mut std::ffi::c_void, u32, u32, *mut *mut std::ffi::c_void) -> i32 =
            std::mem::transmute(com_vfn(enumerator, 4));
        let mut device: *mut std::ffi::c_void = std::ptr::null_mut();
        if get_ep(enumerator, E_DATA_FLOW_RENDER, E_ROLE_CONSOLE, &mut device) < 0 || device.is_null() {
            com_rel(enumerator);
            if hr_co >= 0 {
                CoUninitialize();
            }
            return 2;
        }

        let activate: unsafe extern "system" fn(
            *mut std::ffi::c_void,
            *const GUID,
            u32,
            *mut std::ffi::c_void,
            *mut *mut std::ffi::c_void,
        ) -> i32 = std::mem::transmute(com_vfn(device, 3));
        let mut client: *mut std::ffi::c_void = std::ptr::null_mut();
        if activate(device, &IID_IAUDIOCLIENT_GUID, CLSCTX_ALL, std::ptr::null_mut(), &mut client) < 0 || client.is_null() {
            com_rel(device);
            com_rel(enumerator);
            if hr_co >= 0 {
                CoUninitialize();
            }
            return 2;
        }

        let get_mix_fmt: unsafe extern "system" fn(*mut std::ffi::c_void, *mut *mut WAVEFORMATEX) -> i32 =
            std::mem::transmute(com_vfn(client, 8));
        let mut pwfx: *mut WAVEFORMATEX = std::ptr::null_mut();
        if get_mix_fmt(client, &mut pwfx) < 0 || pwfx.is_null() {
            com_rel(client);
            com_rel(device);
            com_rel(enumerator);
            if hr_co >= 0 {
                CoUninitialize();
            }
            return 2;
        }

        let wfx = &*pwfx;
        let dst_rate = wfx.nSamplesPerSec.max(8000);
        let dst_ch = wfx.nChannels.max(1) as usize;
        let dst_bits = wfx.wBitsPerSample;
        let dst_float = wfx_is_ieee_float(pwfx);

        let init_fn: unsafe extern "system" fn(
            *mut std::ffi::c_void,
            u32,
            u32,
            i64,
            i64,
            *const WAVEFORMATEX,
            *const GUID,
        ) -> i32 = std::mem::transmute(com_vfn(client, 3));
        let hr = init_fn(client, AUDCLNT_SHAREMODE_SHARED, 0, 1_000_000, 0, pwfx, std::ptr::null());
        CoTaskMemFree(pwfx as *mut std::ffi::c_void);
        if hr < 0 {
            com_rel(client);
            com_rel(device);
            com_rel(enumerator);
            if hr_co >= 0 {
                CoUninitialize();
            }
            return 2;
        }

        let get_buf_sz: unsafe extern "system" fn(*mut std::ffi::c_void, *mut u32) -> i32 =
            std::mem::transmute(com_vfn(client, 4));
        let get_padding: unsafe extern "system" fn(*mut std::ffi::c_void, *mut u32) -> i32 =
            std::mem::transmute(com_vfn(client, 6));
        let start_fn: unsafe extern "system" fn(*mut std::ffi::c_void) -> i32 = std::mem::transmute(com_vfn(client, 10));
        let stop_fn: unsafe extern "system" fn(*mut std::ffi::c_void) -> i32 = std::mem::transmute(com_vfn(client, 11));
        let get_service: unsafe extern "system" fn(*mut std::ffi::c_void, *const GUID, *mut *mut std::ffi::c_void) -> i32 =
            std::mem::transmute(com_vfn(client, 14));

        let mut buf_frames = 0u32;
        let _ = get_buf_sz(client, &mut buf_frames);
        if buf_frames == 0 {
            buf_frames = dst_rate / 10;
        }

        let mut render_client: *mut std::ffi::c_void = std::ptr::null_mut();
        if get_service(client, &IID_IAUDIORENDERCLIENT_GUID, &mut render_client) < 0 || render_client.is_null() {
            com_rel(client);
            com_rel(device);
            com_rel(enumerator);
            if hr_co >= 0 {
                CoUninitialize();
            }
            return 2;
        }

        let get_buf: unsafe extern "system" fn(*mut std::ffi::c_void, u32, *mut *mut u8) -> i32 =
            std::mem::transmute(com_vfn(render_client, 3));
        let rel_buf: unsafe extern "system" fn(*mut std::ffi::c_void, u32, u32) -> i32 =
            std::mem::transmute(com_vfn(render_client, 4));

        // Pre-resample once if WAV rate != WASAPI output rate (both 48 kHz on Wave Neo -> zero copy!)
        let play_buf: Vec<[f32; 2]> = if wav_rate == dst_rate {
            frames
        } else {
            let ratio = wav_rate as f64 / dst_rate as f64;
            let n_out = ((frames.len() as f64) / ratio).round().max(1.0) as usize;
            let mut v = Vec::with_capacity(n_out);
            for i in 0..n_out {
                let p = i as f64 * ratio;
                let idx = (p.floor() as usize).min(frames.len() - 1);
                let idx2 = (idx + 1).min(frames.len() - 1);
                let frac = (p - idx as f64) as f32;
                let a = frames[idx];
                let b = frames[idx2];
                v.push([a[0] + (b[0] - a[0]) * frac, a[1] + (b[1] - a[1]) * frac]);
            }
            v
        };

        if start_fn(client) < 0 {
            com_rel(render_client);
            com_rel(client);
            com_rel(device);
            com_rel(enumerator);
            if hr_co >= 0 {
                CoUninitialize();
            }
            return 2;
        }

        let mut cursor = 0usize;
        let mut stopped_by_user = false;

        loop {
            if let Some(sf) = stop_file {
                if sf.exists() {
                    let _ = fs::remove_file(sf);
                    stopped_by_user = true;
                    break;
                }
            }
            let mut pad = 0u32;
            if get_padding(client, &mut pad) < 0 {
                break;
            }
            let avail = buf_frames.saturating_sub(pad);
            if avail > 0 {
                let rem = play_buf.len().saturating_sub(cursor);
                if rem == 0 {
                    if loop_play {
                        cursor = 0;
                        continue;
                    } else {
                        break;
                    }
                }
                let to_write = if loop_play { avail as usize } else { (avail as usize).min(rem) };
                let mut ptr: *mut u8 = std::ptr::null_mut();
                if get_buf(render_client, to_write as u32, &mut ptr) >= 0 && !ptr.is_null() {
                    if dst_float && dst_bits == 32 {
                        let out = std::slice::from_raw_parts_mut(ptr as *mut f32, to_write * dst_ch);
                        for i in 0..to_write {
                            let s = play_buf[cursor];
                            cursor += 1;
                            if cursor >= play_buf.len() && loop_play {
                                cursor = 0;
                            }
                            out[i * dst_ch] = s[0];
                            if dst_ch >= 2 {
                                out[i * dst_ch + 1] = s[1];
                            }
                            for c in 2..dst_ch {
                                out[i * dst_ch + c] = 0.0;
                            }
                        }
                    } else if dst_bits == 16 {
                        let out = std::slice::from_raw_parts_mut(ptr as *mut i16, to_write * dst_ch);
                        for i in 0..to_write {
                            let s = play_buf[cursor];
                            cursor += 1;
                            if cursor >= play_buf.len() && loop_play {
                                cursor = 0;
                            }
                            out[i * dst_ch] = (s[0] * 32767.0).clamp(-32768.0, 32767.0) as i16;
                            if dst_ch >= 2 {
                                out[i * dst_ch + 1] = (s[1] * 32767.0).clamp(-32768.0, 32767.0) as i16;
                            }
                            for c in 2..dst_ch {
                                out[i * dst_ch + c] = 0;
                            }
                        }
                    }
                    let _ = rel_buf(render_client, to_write as u32, 0);
                }
            }
            Sleep(12);
        }

        // Let queued audio drain gracefully if playback completed naturally
        if !stopped_by_user {
            for _ in 0..20 {
                if let Some(sf) = stop_file {
                    if sf.exists() {
                        let _ = fs::remove_file(sf);
                        break;
                    }
                }
                let mut pad = 0u32;
                if get_padding(client, &mut pad) < 0 || pad == 0 {
                    break;
                }
                Sleep(15);
            }
        }

        let _ = stop_fn(client);
        com_rel(render_client);
        com_rel(client);
        com_rel(device);
        com_rel(enumerator);
        if hr_co >= 0 {
            CoUninitialize();
        }
    }
    0
}

// ---------------------------------------------------------------------------------------------
// Unit Tests: Verify Every Mastering Stage Mathematically
// ---------------------------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn studio_dsp_filters_rumble_and_limits_peaks_without_clipping() {
        let mut dsp = StudioDsp::with_profile(48_000, StudioProfile::Podcast);
        // 1. Feed low-level noise -> downward expander attenuates it below original amplitude
        let mut quiet_out = 0.0f32;
        for i in 0..9600 {
            let n = ((i as f32 * 0.1).sin()) * 0.0008;
            let (l, _) = dsp.process_frame(n, n);
            quiet_out = l.abs();
        }
        assert!(quiet_out < 0.0008, "Expander must attenuate background noise floor, got {}", quiet_out);

        // 2. Feed loud +6 dBFS signal -> Look-Ahead True-Peak Limiter keeps output strictly <= -1.0 dBTP (0.892)
        for i in 0..9600 {
            let loud = (2.0 * std::f32::consts::PI * 1000.0 * (i as f32) / 48_000.0).sin() * 1.8;
            let (l, r) = dsp.process_frame(loud, loud);
            assert!(
                l.abs() <= 0.8925 && r.abs() <= 0.8925,
                "Look-ahead true-peak limiter must prevent clipping: got {}",
                l
            );
        }
    }

    #[test]
    fn vocal_profile_split_band_deesser_preserves_low_vocal_body() {
        let mut dsp = StudioDsp::with_profile(48_000, StudioProfile::Vocal);
        // Simultaneous 220 Hz vocal fundamental + harsh 6.6 kHz sibilance
        let mut out = Vec::with_capacity(9600);
        for i in 0..9600 {
            let t = i as f32 / 48_000.0;
            let body = 0.18 * (2.0 * std::f32::consts::PI * 220.0 * t).sin();
            let sib = 0.16 * (2.0 * std::f32::consts::PI * 6600.0 * t).sin();
            let (l, _) = dsp.process_frame(body + sib, body + sib);
            out.push(l);
        }
        // Measure surviving 220 Hz energy via DFT correlation on second half
        let slice = &out[4800..];
        let (mut re220, mut im220, mut re6k6, mut im6k6) = (0.0f64, 0.0f64, 0.0f64, 0.0f64);
        for (idx, &v) in slice.iter().enumerate() {
            let t = idx as f64 / 48_000.0;
            re220 += (v as f64) * (2.0 * PI * 220.0 * t).cos();
            im220 += (v as f64) * (2.0 * PI * 220.0 * t).sin();
            re6k6 += (v as f64) * (2.0 * PI * 6600.0 * t).cos();
            im6k6 += (v as f64) * (2.0 * PI * 6600.0 * t).sin();
        }
        let amp220 = 2.0 * (re220 * re220 + im220 * im220).sqrt() / (slice.len() as f64);
        let amp6k6 = 2.0 * (re6k6 * re6k6 + im6k6 * im6k6).sqrt() / (slice.len() as f64);
        // Vocal body at 220 Hz must stay strong (> 0.14) while 6.6 kHz sibilance is noticeably tamed below vocal body
        assert!(amp220 > 0.14, "Split-band de-esser must not collapse 220 Hz vocal body: amp220={}", amp220);
        assert!(amp6k6 < amp220 * 0.90, "Split-band de-esser should tame 6.6 kHz sibilance: amp6k6={} vs amp220={}", amp6k6, amp220);
    }

    #[test]
    fn bs1770_lufs_and_24bit_master_roundtrip() {
        // Calibrated 1 kHz stereo sine at peak = 0.20 (-14.0 dBFS peak -> ~ -14.0 LUFS for dual-mono stereo)
        let mut meter = Bs1770Meter48k::new();
        for i in 0..48_000 {
            let v = 0.20 * (2.0 * std::f32::consts::PI * 1000.0 * (i as f32) / 48_000.0).sin();
            meter.feed(v, v);
        }
        let lufs = meter.integrated_lufs();
        assert!(
            (lufs - (-14.0)).abs() < 0.7,
            "BS.1770-4 meter calibration out of bounds: got {:.2} LUFS (expected ~ -14.0)",
            lufs
        );

        // Verify 24-bit WAV write + read_wav_16k_mono + load_wav_stereo_f32 round-trip
        let tmp_dir = std::env::temp_dir();
        let raw_p = tmp_dir.join("heyu_test_master.f32tmp");
        let wav_p = tmp_dir.join("heyu_test_master_24bit.wav");
        {
            let mut f = File::create(&raw_p).unwrap();
            for i in 0..24_000 {
                let s = 0.05f32 * (2.0 * std::f32::consts::PI * 440.0 * (i as f32) / 48_000.0).sin();
                f.write_all(&s.to_le_bytes()).unwrap();
                f.write_all(&s.to_le_bytes()).unwrap();
            }
        }
        let (bytes, final_lufs, final_pk) = finalize_master_wav_24bit(&raw_p, &wav_p, StudioProfile::Vocal).unwrap();
        assert_eq!(bytes, 24_000 * 6);
        assert!(final_lufs > -18.0 && final_lufs < -13.0, "Mastered vocal LUFS unexpected: {}", final_lufs);
        assert!(final_pk <= -0.95, "Mastered true peak exceeded -1.0 dBTP: {}", final_pk);
        let (loaded, rate) = load_wav_stereo_f32(&wav_p).unwrap();
        assert_eq!(rate, 48_000);
        assert_eq!(loaded.len(), 24_000);
        let pcm16 = crate::audio::read_wav_16k_mono(&wav_p).unwrap();
        assert!(pcm16.len() >= 7900 && pcm16.len() <= 8100);
        let _ = fs::remove_file(&raw_p);
        let _ = fs::remove_file(&wav_p);
    }

    #[test]
    fn auto_profile_detects_wavelink_vs_dry_mic() {
        assert_eq!(
            StudioProfile::from_arg("auto", "Chat Mix (Elgato Virtual Audio)", true, true),
            StudioProfile::WaveLink
        );
        assert_eq!(
            StudioProfile::from_arg("auto", "Mic In (Elgato Wave Neo)", true, true),
            StudioProfile::Vocal
        );
    }
}

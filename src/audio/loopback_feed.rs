//! Moves Tab 1 audio from the loopback stream through the DSP into the sound card's queue.
//!
//! Everything that has arrived goes to the card at once. The whole safety reserve therefore lies in
//! one place, where it covers late packets as well as a late audio thread. Silence is only added
//! when the card is about to run out and there is nothing left to play. Nothing here guesses whether
//! the player has paused: Windows 11 keeps sending silent packets while nothing plays, older
//! versions may send none at all, and both simply work.
//!
//! This type holds no WASAPI handles, so all of it can be tested without a sound card.

use crate::dsp::{compute_pull_frames, AudioTelemetry, DspPipeline};

/// Sound kept ready ahead of the card. Ordinary PCs hold a thread up for 30 to 90 ms now and then.
const RESERVE_MS: usize = 120;
/// After a dropout the reserve covers the same hold-up and this much more.
const RESERVE_STEP_MS: usize = 40;
const MAX_RESERVE_MS: usize = 240;
/// Silence is added once the card has less than this left, which has to last until the next look.
const LOW_MS: usize = 15;
/// How far a source with a faster clock may run ahead of the card before a piece is cut out.
const SURPLUS_MS: usize = 60;
/// Smaller differences than that wait for silence of this length, where nobody hears the change.
const PAUSE_MS: usize = 100;
const SLACK_MS: usize = 20;
/// Length of the fades around a gap or a cut. Without them every edge is a click.
const FADE_MS: usize = 5;
/// Most sound handled in one step, so the card gets something quickly after a hold-up.
const STEP_MS: usize = 20;
/// A gap longer than this means that the source had stopped (only where Windows then sends nothing).
const LONGEST_DROPOUT_MS: usize = 500;
/// Anything quieter than this (-100 dBFS) is silence.
const SILENCE: f32 = 1e-5;
/// Most input frames per DSP call: `DspPipeline` reserves its buffers for this many.
const SCRATCH_FRAMES: usize = 4096;

/// Silence that is being added because nothing is left to play.
struct Gap {
    /// The sound before it was cut off, and did not end in silence.
    after_sound: bool,
    /// The card had just run dry. That was counted, and this is still the same dropout.
    counted: bool,
    /// Output frames added so far, and how many of them while new sound was already waiting.
    frames: usize,
    waiting: usize,
    /// How late the sound was that should have been here instead.
    late: usize,
}

impl Gap {
    fn new(after_sound: bool, counted: bool) -> Self {
        Self { after_sound, counted, frames: 0, waiting: 0, late: 0 }
    }
}

pub struct LoopbackFeed {
    /// Input frames per output frame.
    ratio: f64,
    // All of these are output frames.
    reserve: usize,
    max_reserve: usize,
    reserve_step: usize,
    low: usize,
    surplus: usize,
    slack: usize,
    longest_dropout: usize,
    fade_out: usize,
    /// Most that the resampler keeps to itself. It is missing from the card's queue.
    held: usize,
    // These three are input frames.
    fade: usize,
    step: usize,
    pause: usize,
    /// What has arrived and not gone through the DSP yet. The newest `fade` frames always wait
    /// here, so the sound can still be faded out if nothing follows.
    input: Vec<f32>,
    arrived: usize,
    /// Length of the silence at the end of what has arrived.
    quiet: usize,
    /// Processed sound that the card had no room for yet.
    out_l: Vec<f64>,
    out_r: Vec<f64>,
    silence: Vec<f32>,
    gap: Option<Gap>,
    cutting: bool,
    /// What the card had left to play after the last look, if it took everything.
    left: usize,
    /// What it has played since something last arrived.
    played: usize,
}

impl LoopbackFeed {
    pub fn new(capture_rate: u32, output_rate: u32, dsp: &DspPipeline) -> Self {
        let ratio = (capture_rate as f64) / (output_rate as f64);
        let input = |ms: usize| (capture_rate as usize) * ms / 1000;
        let output = |ms: usize| (output_rate as usize) * ms / 1000;
        let held = ((dsp.resampler_held_frames() as f64) / ratio).ceil() as usize;
        Self {
            ratio,
            reserve: output(RESERVE_MS) + held,
            max_reserve: output(MAX_RESERVE_MS) + held,
            reserve_step: output(RESERVE_STEP_MS),
            low: output(LOW_MS),
            surplus: output(SURPLUS_MS) + held,
            slack: output(SLACK_MS) + held,
            longest_dropout: output(LONGEST_DROPOUT_MS),
            fade_out: output(FADE_MS),
            held,
            fade: input(FADE_MS),
            step: input(STEP_MS).min(SCRATCH_FRAMES),
            pause: input(PAUSE_MS),
            input: Vec::with_capacity(capture_rate as usize * 2),
            arrived: 0,
            quiet: 0,
            out_l: Vec::with_capacity(output_rate as usize),
            out_r: Vec::with_capacity(output_rate as usize),
            silence: vec![0.0; SCRATCH_FRAMES * 2],
            gap: Some(Gap::new(false, false)),
            cutting: false,
            left: 0,
            played: 0,
        }
    }

    /// Takes interleaved stereo samples from the loopback stream.
    pub fn push(&mut self, samples: &[f32]) {
        let frames = samples.len() / 2;
        self.input.extend_from_slice(samples);
        self.arrived += frames;
        self.quiet = if has_sound(samples) { 0 } else { self.quiet + frames };
    }

    /// Prepares the next piece for the card, which still has `queued` frames to play. Call it after
    /// everything that has arrived was pushed, and again right away while it returns `true`.
    pub fn prepare(
        &mut self,
        queued: usize,
        dsp: &mut DspPipeline,
        telemetry: &AudioTelemetry,
    ) -> bool {
        let rest = queued + self.out_l.len();
        let level = rest + self.to_output(self.input_frames());
        let late = self.lateness(rest);
        let card_is_dry = rest == 0;
        let mut counted = false;
        let mut silence = 0;
        if let Some(gap) = &mut self.gap {
            gap.late = gap.late.max(late);
            self.end_gap(level, telemetry);
        } else if card_is_dry && has_sound(&self.input) {
            silence = self.count_dry_card(level, late, telemetry);
            counted = true;
        }

        let mut more = false;
        if self.gap.is_none() {
            let level = self.balance_in_pause(level);
            self.cut_surplus(level, telemetry);
            let ready = self.input_frames().saturating_sub(self.fade);
            if !self.cutting {
                let take = ready.min(self.step);
                self.process(take, dsp, telemetry);
                more = ready > take;
            }
            if !more && queued + self.out_l.len() < self.low {
                // Nothing else has arrived: let the last of it fade out.
                self.gap = Some(Gap::new(has_sound(&self.input), counted));
                ramp(&mut self.input, 1.0, 0.0);
                self.process(self.input_frames(), dsp, telemetry);
            }
        }
        self.extend_gap(queued, dsp, telemetry);
        if card_is_dry {
            self.start_softly(silence);
        }
        self.left = queued + self.out_l.len();
        more
    }

    /// The processed sound that should go to the card now.
    pub fn ready(&self) -> (&[f64], &[f64]) {
        (&self.out_l, &self.out_r)
    }

    /// Drops what the card has taken.
    pub fn advance(&mut self, frames: usize) {
        self.out_l.drain(..frames);
        self.out_r.drain(..frames);
    }

    fn input_frames(&self) -> usize {
        self.input.len() / 2
    }

    fn to_output(&self, input_frames: usize) -> usize {
        ((input_frames as f64) / self.ratio) as usize
    }

    /// How long the newest sound took to get here, or has been missing. `rest` is what the card had
    /// left to play before it.
    fn lateness(&mut self, rest: usize) -> usize {
        self.played += self.left.saturating_sub(rest);
        let arrived = std::mem::take(&mut self.arrived);
        if arrived == 0 {
            return self.played;
        }
        // If this thread was late, the card may have run dry. Then the sound tells for how long.
        std::mem::take(&mut self.played).max(self.to_output(arrived))
    }

    /// A reserve that is enough for sound which comes this late, and a little more.
    fn deeper_reserve(&self, late: usize) -> usize {
        (self.reserve.max(late + self.held) + self.reserve_step).min(self.max_reserve)
    }

    /// This thread was held up for so long that the card has played everything it had. Returns how
    /// much silence has to go in front of the sound, so the reserve is deep enough from now on.
    fn count_dry_card(&mut self, level: usize, late: usize, telemetry: &AudioTelemetry) -> usize {
        let missed = late.saturating_sub(self.left);
        self.reserve = self.deeper_reserve(late);
        let silence = self.reserve.saturating_sub(level).min(self.reserve_step + self.held);
        telemetry.inc_xrun();
        telemetry.add_inserted_silence_frames((missed + silence) as u32);
        silence
    }

    /// Fades in what the card gets after it had run dry, behind some silence.
    fn start_softly(&mut self, silence: usize) {
        let fade = self.fade_out.min(self.out_l.len());
        for out in [&mut self.out_l, &mut self.out_r] {
            for (i, v) in out[..fade].iter_mut().enumerate() {
                *v *= (i as f64) / (fade as f64);
            }
            out.splice(0..0, std::iter::repeat_n(0.0, silence));
        }
    }

    /// Goes on playing once the reserve is complete again.
    fn end_gap(&mut self, level: usize, telemetry: &AudioTelemetry) {
        let Some(gap) = &self.gap else { return };
        if self.input_frames() < self.fade {
            return;
        }
        let start = &self.input[..self.fade * 2];
        // With silence on either side, nobody hears that it took a little longer.
        let dropout = gap.after_sound && gap.frames <= self.longest_dropout && has_sound(start);
        let reserve = match (dropout, gap.counted) {
            (false, _) => self.reserve,
            (true, false) => self.deeper_reserve(gap.late),
            // It is one step deeper already, but how late the sound was only shows now.
            (true, true) => (gap.late + self.held + self.reserve_step)
                .clamp(self.reserve, self.max_reserve),
        };
        // A sound that is shorter than the reserve must not wait for the next one.
        if level < reserve && gap.waiting < reserve {
            return;
        }
        ramp(&mut self.input[..self.fade * 2], 0.0, 1.0);
        if dropout {
            if !gap.counted {
                telemetry.inc_xrun();
            }
            telemetry.add_inserted_silence_frames(gap.frames as u32);
            self.reserve = reserve;
        }
        self.gap = None;
    }

    /// Adds only as much silence as the card needs until the next look. It goes through the DSP,
    /// so the sound still inside is heard now and not at the start of whatever plays next.
    fn extend_gap(&mut self, queued: usize, dsp: &mut DspPipeline, telemetry: &AudioTelemetry) {
        while self.gap.is_some() && queued + self.out_l.len() < self.low {
            let frames = compute_pull_frames(
                self.low - queued - self.out_l.len(),
                self.ratio,
                dsp.resampler_input_frames_needed(),
                SCRATCH_FRAMES,
            );
            let (l, r) = dsp.process_frames(&self.silence[..frames * 2], telemetry);
            self.out_l.extend_from_slice(l);
            self.out_r.extend_from_slice(r);
            let added = self.to_output(frames);
            let waiting = !self.input.is_empty();
            if let Some(gap) = &mut self.gap {
                gap.frames += added;
                gap.waiting += if waiting { added } else { 0 };
            }
        }
    }

    /// Two clocks never run at quite the same speed, so the reserve slowly grows or shrinks. Makes
    /// a pause a little shorter or longer to put it right. Returns the new level.
    fn balance_in_pause(&mut self, level: usize) -> usize {
        let pausing = self.quiet >= self.input_frames().max(self.pause);
        if !pausing || level.abs_diff(self.reserve) < self.slack {
            return level;
        }
        let frames = ((level.abs_diff(self.reserve) as f64) * self.ratio) as usize;
        if level < self.reserve {
            self.input.splice(0..0, std::iter::repeat_n(0.0, frames * 2));
            level + self.to_output(frames)
        } else {
            let frames = frames.min(self.input_frames());
            self.input.drain(..frames * 2);
            level - self.to_output(frames)
        }
    }

    /// The same while sound plays, if the source clock runs faster than the card's: cuts out a
    /// piece once it is too much, and blends the two ends into each other.
    fn cut_surplus(&mut self, level: usize, telemetry: &AudioTelemetry) {
        self.cutting |= level > self.reserve + self.surplus;
        if !self.cutting {
            return;
        }
        let cut = ((level.saturating_sub(self.reserve) as f64) * self.ratio) as usize;
        if cut <= self.fade {
            self.cutting = false;
            return;
        }
        // The card still has plenty to play while the far end of the cut is on its way.
        if self.input_frames() < cut + self.fade {
            return;
        }
        for i in 0..self.fade * 2 {
            let gain = ((i / 2) as f32) / (self.fade as f32);
            self.input[cut * 2 + i] = self.input[cut * 2 + i] * gain + self.input[i] * (1.0 - gain);
        }
        if has_sound(&self.input[..cut * 2]) {
            telemetry.add_drift_trim_frames(cut as u32);
        }
        self.input.drain(..cut * 2);
        self.cutting = false;
    }

    fn process(&mut self, frames: usize, dsp: &mut DspPipeline, telemetry: &AudioTelemetry) {
        for part in self.input[..frames * 2].chunks(SCRATCH_FRAMES * 2) {
            let (l, r) = dsp.process_frames(part, telemetry);
            self.out_l.extend_from_slice(l);
            self.out_r.extend_from_slice(r);
        }
        self.input.drain(..frames * 2);
    }
}

fn has_sound(samples: &[f32]) -> bool {
    samples.iter().any(|v| v.abs() >= SILENCE)
}

/// Fades interleaved stereo samples from one gain to another.
fn ramp(samples: &mut [f32], from: f32, to: f32) {
    let frames = samples.len() / 2;
    for (i, v) in samples.iter_mut().enumerate() {
        *v *= from + (to - from) * ((i / 2) as f32) / (frames as f32);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dsp::DspSettings;
    use std::collections::VecDeque;
    use std::f64::consts::PI;

    const RATE_PAIRS: [(u32, u32); 5] = [
        (48000, 48000),
        (44100, 48000),
        (48000, 44100),
        (96000, 48000),
        (48000, 192000),
    ];

    fn flat_settings() -> DspSettings {
        DspSettings {
            volume_percent: 100.0,
            fir_eq_enabled: false,
            loudness_enabled: false,
            crossfeed_enabled: false,
            limiter_enabled: false,
            dither_enabled: false,
            ..DspSettings::default()
        }
    }

    /// Always between 0.2 and 0.4, so any quieter output sample belongs to a gap. Slow enough to
    /// keep rising or falling during a fade.
    fn voice(n: usize) -> f64 {
        0.3 + 0.1 * (2.0 * PI * 50.0 * (n as f64) / 48000.0).sin()
    }

    fn is_audible(v: f64) -> bool {
        v.abs() > 0.1
    }

    /// The largest jump from one sample to the next. A click is a large one.
    fn steepest(played: &[f64]) -> f64 {
        played.windows(2).map(|w| (w[1] - w[0]).abs()).fold(0.0, f64::max)
    }

    #[derive(Clone, Copy, PartialEq)]
    enum App {
        Plays,
        /// Paused on Windows 11, which keeps sending packets of silence.
        SendsSilence,
        /// Paused on older versions of Windows, which send nothing.
        SendsNothing,
    }

    /// Stands in for the playing app, Windows, the audio thread and the sound card.
    struct Rig {
        dsp: DspPipeline,
        telemetry: AudioTelemetry,
        feed: LoopbackFeed,
        capture_rate: f64,
        output_rate: f64,
        /// Speed of the app's clock relative to the card's.
        speed: f64,
        app: App,
        produced: f64,
        packet: Vec<f32>,
        on_the_way: Vec<f32>,
        sent: usize,
        card: VecDeque<f64>,
        card_size: usize,
        card_due: f64,
        played: Vec<f64>,
    }

    impl Rig {
        fn new(capture_rate: u32, output_rate: u32) -> Self {
            let dsp = DspPipeline::new_fixed_latency(capture_rate, output_rate, &flat_settings());
            let feed = LoopbackFeed::new(capture_rate, output_rate, &dsp);
            Self {
                dsp,
                telemetry: AudioTelemetry::default(),
                feed,
                capture_rate: capture_rate as f64,
                output_rate: output_rate as f64,
                speed: 1.0,
                app: App::Plays,
                produced: 0.0,
                packet: Vec::new(),
                on_the_way: Vec::new(),
                sent: 0,
                card: VecDeque::new(),
                card_size: output_rate as usize * 3 / 10,
                card_due: 0.0,
                played: Vec::new(),
            }
        }

        /// 5 ms go by. The app makes sound in packets of 10 ms, and the card plays.
        fn tick(&mut self, packets_arrive: bool, thread_runs: bool) {
            self.produced += self.capture_rate * self.speed / 200.0;
            let frames = self.produced as usize;
            self.produced -= frames as f64;
            for _ in 0..if self.app == App::SendsNothing { 0 } else { frames } {
                let v = if self.app == App::Plays { voice(self.sent) } else { 0.0 };
                self.sent += (self.app == App::Plays) as usize;
                self.packet.extend([v as f32, (v * 0.5) as f32]);
                if self.packet.len() == self.capture_rate as usize / 100 * 2 {
                    self.on_the_way.append(&mut self.packet);
                }
            }
            self.card_due += self.output_rate / 200.0;
            while self.card_due >= 1.0 {
                self.card_due -= 1.0;
                let v = self.card.pop_front().unwrap_or(0.0);
                self.played.push(v);
            }
            if packets_arrive {
                self.feed.push(&std::mem::take(&mut self.on_the_way));
            }
            if thread_runs {
                self.look();
            }
        }

        fn look(&mut self) {
            loop {
                let more = self.feed.prepare(self.card.len(), &mut self.dsp, &self.telemetry);
                let (l, r) = self.feed.ready();
                let frames = l.len().min(self.card_size - self.card.len());
                for (&l, &r) in l[..frames].iter().zip(r) {
                    assert!((r - l * 0.5).abs() < 1e-6, "channels drifted apart: {l} / {r}");
                    self.card.push_back(l);
                }
                self.feed.advance(frames);
                if !more {
                    break;
                }
            }
        }

        fn run(&mut self, ms: usize, app: App) {
            self.app = app;
            for _ in 0..ms / 5 {
                self.tick(true, true);
            }
        }

        fn play(&mut self, ms: usize) {
            self.run(ms, App::Plays);
        }

        /// The app plays on, but its packets are held back for a while.
        fn hold_packets(&mut self, ms: usize) {
            for _ in 0..ms / 5 {
                self.tick(false, true);
            }
        }

        /// Everything goes on except the audio thread. It reads the packets when it wakes up.
        fn hold_thread(&mut self, ms: usize) {
            for _ in 0..ms / 5 {
                self.tick(false, false);
            }
        }

        fn underruns(&self) -> usize {
            self.telemetry.snapshot().4 as usize
        }

        /// Dropped, inserted and cut out frames.
        fn health(&self) -> (u32, u32, u32) {
            self.telemetry.health_snapshot()
        }

        /// What was sent, in frames of the card's rate.
        fn sent_out(&self) -> f64 {
            (self.sent as f64) * self.output_rate / self.capture_rate
        }

        fn heard(&self) -> Vec<f64> {
            self.played.iter().copied().filter(|&v| is_audible(v)).collect()
        }

        /// Lengths in ms of the silent stretches between the first and the last audible sample.
        fn gaps(&self) -> Vec<f64> {
            let first = self.played.iter().position(|&v| is_audible(v)).unwrap();
            let last = self.played.iter().rposition(|&v| is_audible(v)).unwrap();
            self.played[first..=last]
                .split(|&v| is_audible(v))
                .filter(|gap| !gap.is_empty())
                .map(|gap| (gap.len() as f64) * 1000.0 / self.output_rate)
                .collect()
        }

        fn assert_no_gap(&self, label: &str) {
            assert!(self.gaps().is_empty(), "{label}: gaps {:?}", self.gaps());
            assert_eq!((self.underruns(), self.health()), (0, (0, 0, 0)), "{label}");
        }

        /// The ends of a fade are too quiet to be recognised, which is a third of its length.
        fn assert_all_heard(&self, fades: usize, label: &str) {
            let (heard, sent) = (self.heard().len() as f64, self.sent_out());
            let quiet = (fades * FADE_MS) as f64 * self.output_rate / 1000.0 / 2.0;
            assert!(
                heard <= sent + 8.0 && heard >= sent - quiet - 8.0,
                "{label}: heard {heard} of {sent} frames"
            );
        }
    }

    #[test]
    fn steady_music_has_no_gap_at_any_rate() {
        for (capture_rate, output_rate) in RATE_PAIRS {
            let label = format!("{capture_rate} -> {output_rate}");
            let mut rig = Rig::new(capture_rate, output_rate);
            rig.play(3000);
            rig.assert_no_gap(&label);
            rig.run(600, App::SendsSilence);
            rig.assert_no_gap(&label);
            rig.assert_all_heard(1, &label);
        }
    }

    #[test]
    fn every_sample_comes_out_once_and_in_order() {
        let mut rig = Rig::new(48000, 48000);
        rig.play(500);
        rig.hold_thread(60);
        rig.play(200);
        rig.hold_packets(60);
        rig.play(500);
        rig.run(600, App::SendsSilence);
        let start = rig.played.iter().position(|&v| v != 0.0).unwrap();
        // The very first frames fade in, and frame 0 is silent because of it.
        for n in rig.feed.fade..rig.sent {
            let (got, want) = (rig.played[start + n - 1], voice(n) as f32 as f64);
            assert!((got - want).abs() < 1e-9, "sample {n}: {got} instead of {want}");
        }
    }

    #[test]
    fn hold_ups_of_an_ordinary_pc_are_not_heard() {
        for (capture_rate, output_rate) in RATE_PAIRS[..3].iter().copied() {
            for ms in [20, 50, 80] {
                let label = format!("{capture_rate} -> {output_rate}, {ms} ms");
                let mut rig = Rig::new(capture_rate, output_rate);
                for round in 0..8 {
                    // 5 ms more each time, so the hold-up hits every phase of the packets.
                    rig.play(300 + 5 * round);
                    rig.hold_thread(ms);
                    rig.play(300);
                    rig.hold_packets(ms);
                }
                rig.assert_no_gap(&label);
                rig.run(600, App::SendsSilence);
                rig.assert_all_heard(1, &label);
            }
        }
    }

    #[test]
    fn a_long_hold_up_is_heard_once_and_then_covered() {
        for (capture_rate, output_rate) in RATE_PAIRS[..3].iter().copied() {
            for (who, hold) in [
                ("thread", Rig::hold_thread as fn(&mut Rig, usize)),
                ("packets", Rig::hold_packets),
            ] {
                let label = format!("{capture_rate} -> {output_rate}, {who}");
                let mut rig = Rig::new(capture_rate, output_rate);
                // With a resampler, the reserve is deeper from the start.
                let ms = if capture_rate == output_rate { 150 } else { 190 };
                let mut heard = Vec::new();
                for round in 0..8 {
                    rig.play(500 + 5 * round);
                    hold(&mut rig, ms);
                    rig.play(500);
                    heard.push(rig.gaps().len());
                }
                assert_eq!(heard, [1; 8], "{label}: gaps {:?}", rig.gaps());
                assert_eq!(rig.underruns(), 1, "{label}");
                let counted = (rig.health().1 as f64) * 1000.0 / rig.output_rate;
                assert!(
                    (rig.gaps()[0] - counted).abs() < 12.0,
                    "{label}: {:?} ms of silence, counted {counted}",
                    rig.gaps()
                );
                rig.run(600, App::SendsSilence);
                rig.assert_all_heard(3, &label);
                assert_eq!((rig.health().0, rig.health().2), (0, 0), "{label}: sound was lost");
            }
        }
    }

    #[test]
    fn a_dropout_is_counted_once_even_if_the_sound_is_still_missing() {
        // The thread and the packets are late together. When the thread wakes up, the card is dry
        // and only the last moment of the sound, or one packet more, is there to play.
        for (capture_rate, output_rate) in RATE_PAIRS[..3].iter().copied() {
            for packets in [0, 1] {
                let label = format!("{capture_rate} -> {output_rate}, {packets} packets");
                let mut rig = Rig::new(capture_rate, output_rate);
                rig.play(500);
                rig.hold_thread(190);
                let late = rig.on_the_way.split_off(capture_rate as usize / 100 * 2 * packets);
                rig.tick(true, true);
                rig.on_the_way.splice(0..0, late);
                rig.hold_packets(20);
                rig.play(500);
                assert_eq!(rig.underruns(), 1, "{label}");
                // The same once more is covered now.
                let gaps = rig.gaps().len();
                rig.hold_thread(190);
                rig.play(500);
                assert_eq!((rig.gaps().len(), rig.underruns()), (gaps, 1), "{label}");
                assert!(rig.health().1 > 0, "{label}");
                assert_eq!((rig.health().0, rig.health().2), (0, 0), "{label}: sound was lost");
            }
        }
    }

    #[test]
    fn a_gap_begins_and_ends_softly() {
        let mut rig = Rig::new(48000, 48000);
        rig.play(500);
        rig.hold_packets(160);
        rig.play(500);
        assert_eq!(rig.gaps().len(), 1);
        assert!(steepest(&rig.played) < 0.004, "a step of {}", steepest(&rig.played));

        // When the card itself runs dry, only the restart can be soft.
        let mut rig = Rig::new(48000, 48000);
        rig.play(500);
        rig.hold_thread(160);
        let gap = rig.played.len();
        rig.play(500);
        assert_eq!(rig.gaps().len(), 1);
        assert!(steepest(&rig.played[gap..]) < 0.004);
    }

    #[test]
    fn a_pause_sent_as_silence_keeps_its_length() {
        for (capture_rate, output_rate) in RATE_PAIRS {
            for pause in [10, 30, 60, 100, 400] {
                let label = format!("{capture_rate} -> {output_rate}, {pause} ms");
                let mut rig = Rig::new(capture_rate, output_rate);
                rig.play(400);
                rig.run(pause, App::SendsSilence);
                rig.play(400);
                rig.hold_thread(50);
                rig.play(400);
                let gaps = rig.gaps();
                assert_eq!(gaps.len(), 1, "{label}: gaps {gaps:?}");
                assert!((gaps[0] - pause as f64).abs() < 1.0, "{label}: gaps {gaps:?}");
                assert_eq!((rig.underruns(), rig.health()), (0, (0, 0, 0)), "{label}");
            }
        }
    }

    #[test]
    fn a_source_that_stops_is_played_to_its_end() {
        for (capture_rate, output_rate) in RATE_PAIRS {
            // Even a sound that is much shorter than the reserve.
            for ms in [20, 50, 400] {
                let label = format!("{capture_rate} -> {output_rate}, {ms} ms");
                let mut rig = Rig::new(capture_rate, output_rate);
                rig.play(ms);
                rig.run(900, App::SendsNothing);
                rig.assert_all_heard(2, &label);
                let leftover = rig.played[rig.played.len() - output_rate as usize / 10..]
                    .iter()
                    .fold(0.0_f64, |m, v| m.max(v.abs()));
                assert!(leftover < 1e-9, "{label}: still playing at {leftover}");

                rig.play(400);
                rig.run(600, App::SendsNothing);
                rig.assert_all_heard(4, &label);
                assert_eq!(rig.gaps().len(), 1, "{label}: gaps {:?}", rig.gaps());
                assert_eq!((rig.underruns(), rig.health()), (0, (0, 0, 0)), "{label}");
            }
        }
    }

    #[test]
    fn silence_that_takes_longer_is_not_a_dropout() {
        let mut rig = Rig::new(48000, 48000);
        rig.play(400);
        rig.run(200, App::SendsSilence);
        rig.hold_packets(180);
        rig.run(100, App::SendsSilence);
        rig.hold_thread(180);
        rig.run(300, App::SendsSilence);
        rig.play(400);
        assert_eq!((rig.underruns(), rig.health()), (0, (0, 0, 0)));
    }

    #[test]
    fn a_faster_card_clock_makes_few_gaps_and_loses_nothing() {
        // The card plays 1% faster than the app delivers, so 200 ms go missing in 20 s.
        let mut rig = Rig::new(48000, 48000);
        rig.speed = 0.99;
        rig.play(20_000);
        let gaps = rig.gaps();
        assert!((1..=3).contains(&gaps.len()), "gaps: {gaps:?}");
        assert_eq!(rig.underruns(), gaps.len());
        rig.run(600, App::SendsSilence);
        rig.assert_all_heard(1 + 2 * gaps.len(), "card 1% faster");
    }

    #[test]
    fn short_pauses_keep_two_different_clocks_together() {
        // 1% is far more than real clocks differ by. Without the pauses, the reserve would be used
        // up (or a surplus cut out) after about ten seconds.
        for speed in [0.99, 1.01] {
            for (capture_rate, output_rate) in [(48000, 48000), (44100, 48000)] {
                let mut rig = Rig::new(capture_rate, output_rate);
                rig.speed = speed;
                for _ in 0..16 {
                    rig.play(1500);
                    rig.run(300, App::SendsSilence);
                }
                let label = format!("{capture_rate} -> {output_rate}, speed {speed}");
                let gaps = rig.gaps();
                assert_eq!(gaps.len(), 15, "{label}: gaps {gaps:?}");
                assert!(gaps.iter().all(|ms| (190.0..410.0).contains(ms)), "{label}: {gaps:?}");
                assert_eq!((rig.underruns(), rig.health()), (0, (0, 0, 0)), "{label}");
            }
        }
    }

    #[test]
    fn a_faster_source_clock_only_loses_what_is_counted() {
        // The app delivers 1% more than the card plays: 200 ms in 20 s.
        let mut rig = Rig::new(48000, 48000);
        rig.speed = 1.01;
        rig.play(20_000);
        // The two ends of a cut are blended, so it does not click.
        assert!(steepest(&rig.played) < 0.004, "a step of {}", steepest(&rig.played));
        rig.run(900, App::SendsSilence);
        assert!(rig.gaps().is_empty(), "gaps: {:?}", rig.gaps());
        let cut = rig.health().2 as usize;
        assert!(cut > 0);
        assert_eq!(rig.underruns(), 0);
        let (heard, kept) = (rig.heard().len(), rig.sent - cut);
        assert!(heard.abs_diff(kept) < 300, "heard {heard} of {kept}");
    }

    #[test]
    fn a_card_that_takes_little_at_a_time_gets_everything() {
        // A driver with a short buffer, and one that refuses to take anything for a moment.
        let mut rig = Rig::new(48000, 48000);
        rig.card_size = 48 * 60;
        rig.play(1000);
        rig.card_size = rig.card.len();
        rig.play(15);
        rig.card_size = 48 * 60;
        rig.play(1000);
        rig.run(600, App::SendsSilence);
        rig.assert_no_gap("short buffer");
        rig.assert_all_heard(1, "short buffer");
    }

    #[test]
    fn volume_changed_during_a_pause_applies_from_the_first_sample() {
        for pause in [App::SendsSilence, App::SendsNothing] {
            let mut rig = Rig::new(48000, 48000);
            rig.play(240);
            rig.run(300, pause);
            let quieter = DspSettings { volume_percent: 50.0, ..flat_settings() };
            rig.dsp.apply_settings(&quieter, false);
            rig.run(300, pause);
            rig.played.clear();
            rig.play(400);
            let loudest = rig.played.iter().fold(0.0_f64, |m, v| m.max(v.abs()));
            let allowed = 0.4 * DspPipeline::percent_to_linear(50.0);
            assert!(
                loudest > 0.0 && loudest <= allowed * 1.001,
                "{loudest} exceeds the new volume ({allowed})"
            );
        }
    }
}

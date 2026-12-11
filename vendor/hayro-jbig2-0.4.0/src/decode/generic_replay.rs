//! Opt-in, single-threaded offline replay of real template-0 invocations.
//! Timings are separate experiments, not additive shares of production time.
use super::*;
use std::{cell::RefCell, hint::black_box, time::Instant};

#[derive(Default)]
struct Session {
    enabled: bool,
    counts: [usize; 4],
    rows: Vec<[u64; 7]>,
}
thread_local! { static SESSION: RefCell<Session> = RefCell::new(Session::default()); }

/// Start a bounded sample: up to eight regions per width bucket, 1K..=1M pixels each.
pub fn replay_reset() {
    SESSION.with(|s| {
        *s.borrow_mut() = Session {
            enabled: true,
            ..Session::default()
        }
    });
}
/// Stop sampling. Rows: width, height, decoded bits, combined ns, gathering ns,
/// entropy ns, trace bytes. Each time is the median of five warmed repetitions.
pub fn replay_take() -> Vec<[u64; 7]> {
    SESSION.with(|s| {
        let mut s = s.borrow_mut();
        s.enabled = false;
        core::mem::take(&mut s.rows)
    })
}

#[derive(Clone, Copy)]
struct Event {
    index: usize,
    pixel: u32,
    after: ArithmeticDecoderContext,
}
struct Recorder<'a> {
    decoder: ArithmeticDecoder<'a>,
    base: usize,
    events: Vec<Event>,
}
impl Recorder<'_> {
    fn read_bit(&mut self, context: &mut ArithmeticDecoderContext) -> u32 {
        let index = context as *mut ArithmeticDecoderContext as usize - self.base;
        let pixel = self.decoder.read_bit(context);
        self.events.push(Event {
            index,
            pixel,
            after: *context,
        });
        pixel
    }
    fn decode_mps_run(&mut self, _: ArithmeticDecoderContext, _: u32) -> bool {
        false
    }
}
struct Script<'a> {
    events: &'a [Event],
    pos: usize,
    base: usize,
    validate: bool,
}
impl Script<'_> {
    #[inline(always)]
    fn read_bit(&mut self, context: &mut ArithmeticDecoderContext) -> u32 {
        let event = self.events[self.pos];
        self.pos += 1;
        let index = context as *mut ArithmeticDecoderContext as usize - self.base;
        black_box(index);
        if self.validate {
            assert_eq!(index, event.index);
        }
        *context = event.after;
        event.pixel
    }
    fn decode_mps_run(&mut self, _: ArithmeticDecoderContext, _: u32) -> bool {
        false
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replay_matches_entropy_contexts_and_production_at_byte_word_edges() {
        let mut random = vec![0; 4096];
        let mut seed = 0x1234_5678u32;
        for byte in &mut random {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            *byte = seed as u8;
        }
        for width in [7, 8, 9, 31, 32, 33, 63, 64, 65, 127, 128, 129] {
            for tpgdon in [false, true] {
                for data in [&[][..], &[0xff; 64][..], &random[..]] {
                    replay_reset();
                    let bitmap = Bitmap::new(width, 1024u32.div_ceil(width)).unwrap();
                    let decoder = ArithmeticDecoder::new(data);
                    let contexts = vec![ArithmeticDecoderContext::default(); 65536];
                    capture(&bitmap, &decoder, &contexts, tpgdon);
                    let rows = replay_take();
                    assert_eq!(rows.len(), 1);
                    assert_eq!(rows[0][0], u64::from(width));
                    assert!(rows[0][2] > 0);
                    capture(&bitmap, &decoder, &contexts, tpgdon);
                    assert!(replay_take().is_empty());
                }
            }
        }
    }
}

struct NoRun<'a>(ArithmeticDecoder<'a>);
impl NoRun<'_> {
    #[inline(always)]
    fn read_bit(&mut self, context: &mut ArithmeticDecoderContext) -> u32 {
        self.0.read_bit(context)
    }
    fn decode_mps_run(&mut self, _: ArithmeticDecoderContext, _: u32) -> bool {
        false
    }
}
fn same_contexts(a: &[ArithmeticDecoderContext], b: &[ArithmeticDecoderContext]) {
    assert_eq!(a.len(), b.len());
    for (a, b) in a.iter().zip(b) {
        assert_eq!((a.index(), a.mps()), (b.index(), b.mps()));
    }
}
fn median(mut samples: [u64; 5]) -> u64 {
    samples.sort_unstable();
    samples[2]
}

pub(super) fn capture(
    bitmap: &Bitmap,
    decoder: &ArithmeticDecoder<'_>,
    contexts: &[ArithmeticDecoderContext],
    tpgdon: bool,
) {
    let bucket = match bitmap.width {
        0..=8 => 0,
        9..=32 => 1,
        33..=128 => 2,
        _ => 3,
    };
    let selected = SESSION.with(|s| {
        let mut s = s.borrow_mut();
        if !s.enabled
            || s.counts[bucket] >= 8
            || u64::from(bitmap.width) * u64::from(bitmap.height) > 1_000_000
            || u64::from(bitmap.width) * u64::from(bitmap.height) < 1_024
        {
            return false;
        }
        s.counts[bucket] += 1;
        true
    });
    if !selected {
        return;
    }
    let sltp_context = sltp_context(Template::Template0);
    let mut recorded_bitmap = bitmap.clone();
    let mut recorded_contexts = contexts.to_vec();
    let mut recorder = Recorder {
        decoder: decoder.clone(),
        base: recorded_contexts.as_ptr() as usize,
        events: Vec::new(),
    };
    decode_default_template_fast_loop!(
        recorded_bitmap,
        recorder,
        recorded_contexts,
        tpgdon,
        sltp_context,
        DEFAULT_TEMPLATE0_FAST_PARAMS
    );
    let events = &recorder.events;
    // Validate context gathering independently, including LTP and partial bytes.
    let mut gathered = bitmap.clone();
    let mut gathered_contexts = contexts.to_vec();
    let mut script = Script {
        events,
        pos: 0,
        base: gathered_contexts.as_ptr() as usize,
        validate: true,
    };
    decode_default_template_fast_loop!(
        gathered,
        script,
        gathered_contexts,
        tpgdon,
        sltp_context,
        DEFAULT_TEMPLATE0_FAST_PARAMS
    );
    assert_eq!(script.pos, events.len());
    assert_eq!(gathered.data, recorded_bitmap.data);
    same_contexts(&gathered_contexts, &recorded_contexts);
    // Validate entropy-only replay against every recorded bit and final registers.
    let mut entropy = decoder.clone();
    let mut entropy_contexts = contexts.to_vec();
    for event in events {
        assert_eq!(
            entropy.read_bit(&mut entropy_contexts[event.index]),
            event.pixel
        );
    }
    assert_eq!(entropy, recorder.decoder);
    same_contexts(&entropy_contexts, &recorded_contexts);
    // Also verify the production run shortcut agrees with the no-run reference.
    let mut production_bitmap = bitmap.clone();
    let mut production_contexts = contexts.to_vec();
    let mut production_decoder = decoder.clone();
    decode_default_template_fast_loop!(
        production_bitmap,
        production_decoder,
        production_contexts,
        tpgdon,
        sltp_context,
        DEFAULT_TEMPLATE0_FAST_PARAMS
    );
    assert_eq!(production_bitmap.data, recorded_bitmap.data);
    assert_eq!(production_decoder, recorder.decoder);
    same_contexts(&production_contexts, &recorded_contexts);

    let mut combined_ns = [0; 5];
    let mut gathering_ns = [0; 5];
    let mut entropy_ns = [0; 5];
    for repeat in 0..6 {
        // Allocation, copying and state resets deliberately stay outside timing.
        let mut output = bitmap.clone();
        let mut states = contexts.to_vec();
        let mut combined = NoRun(decoder.clone());
        let start = Instant::now();
        decode_default_template_fast_loop!(
            output,
            combined,
            states,
            tpgdon,
            sltp_context,
            DEFAULT_TEMPLATE0_FAST_PARAMS
        );
        black_box((&output.data, &states, &combined.0));
        let combined_time = start.elapsed().as_nanos() as u64;
        let mut output = bitmap.clone();
        let mut states = contexts.to_vec();
        let mut script = Script {
            events,
            pos: 0,
            base: 0,
            validate: false,
        };
        let start = Instant::now();
        decode_default_template_fast_loop!(
            output,
            script,
            states,
            tpgdon,
            sltp_context,
            DEFAULT_TEMPLATE0_FAST_PARAMS
        );
        black_box((&output.data, &states, script.pos));
        let gathering_time = start.elapsed().as_nanos() as u64;
        let mut entropy = decoder.clone();
        let mut states = contexts.to_vec();
        let start = Instant::now();
        for event in black_box(events) {
            black_box(entropy.read_bit(&mut states[event.index]));
        }
        black_box((&states, &entropy));
        let entropy_time = start.elapsed().as_nanos() as u64;
        if repeat != 0 {
            combined_ns[repeat - 1] = combined_time;
            gathering_ns[repeat - 1] = gathering_time;
            entropy_ns[repeat - 1] = entropy_time;
        }
    }
    SESSION.with(|s| {
        s.borrow_mut().rows.push([
            u64::from(bitmap.width),
            u64::from(bitmap.height),
            events.len() as u64,
            median(combined_ns),
            median(gathering_ns),
            median(entropy_ns),
            (events.len() * size_of::<Event>()) as u64,
        ])
    });
}

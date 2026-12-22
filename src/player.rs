use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gst::prelude::*;
use gstreamer as gst;
use gtk::{gdk, glib};

use crate::config::{Config, clear_position, save_position};
use crate::pipeline::{Playing, build_pipeline};
use crate::source::Source;
use crate::subtitles::SubtitleSource;

/// Applied to the video widget so the letterbox area around the picture
/// can be styled black without affecting the rest of the interface.
pub const VIDEO_CSS_CLASS: &str = "video-surface";

/// Key auto-repeat delivers a fresh press event for as long as a key is
/// held, and GTK's key controller doesn't distinguish a repeat from a
/// genuine new press. Debouncing is what keeps "hold space" from
/// rapid-fire toggling play/pause.
const TOGGLE_DEBOUNCE: Duration = Duration::from_millis(300);

/// One press moves this far. Long enough to clear a scene, short enough to
/// tap repeatedly.
pub const STEP_SECONDS: f64 = 10.0;

/// How long a direction must be held before it scrubs rather than stepping.
/// Comfortably longer than a deliberate tap and shorter than any key-repeat
/// delay, so the two never get confused.
const HOLD_THRESHOLD: Duration = Duration::from_millis(350);

/// Seconds of film per second of holding, by how long it has been held.
///
/// Expressed as a rate rather than a step size on purpose: the movement is
/// driven by a timer, so it stays smooth regardless of how fast the keyboard
/// or controller happens to repeat. Raising the step size instead is what
/// made the fast tiers lurch.
const SCRUB_RATES: [(Duration, f64); 4] = [
    (Duration::from_secs(0), 60.0),
    (Duration::from_secs(2), 150.0),
    (Duration::from_secs(4), 350.0),
    (Duration::from_secs(6), 800.0),
];

/// Whether a stream id names a subtitle, according to the collection it came
/// from. Unknown ids are treated as not-subtitles, so a stream that cannot be
/// identified keeps playing rather than being dropped silently.
fn is_text(collection: Option<&gst::StreamCollection>, id: &str) -> bool {
    collection.is_some_and(|collection| {
        collection.iter().any(|stream| {
            stream.stream_id().is_some_and(|found| found == id)
                && stream.stream_type().contains(gst::StreamType::TEXT)
        })
    })
}

/// Whether a stream id names an audio stream, according to the collection it
/// came from. The counterpart of [`is_text`], and unknown ids are treated the
/// same way: not audio, so anything unidentifiable keeps playing.
fn is_audio(collection: Option<&gst::StreamCollection>, id: &str) -> bool {
    collection.is_some_and(|collection| {
        collection.iter().any(|stream| {
            stream.stream_id().is_some_and(|found| found == id)
                && stream.stream_type().contains(gst::StreamType::AUDIO)
        })
    })
}

/// Whether a message came from the video's own decoder, rather than from one
/// of the chains that decode a file beside it.
///
/// **Every separate audio or subtitle file is a `urisourcebin` and a decoder
/// of its own inside the same pipeline**, and they announce their streams onto
/// the same bus. Taking whichever arrived last meant a film played with a
/// separate soundtrack ended up describing *that soundtrack's* streams: one
/// audio stream, numbered from zero, with ids the video's decoder has never
/// heard of. So asking for track 1 was answered "the file has no audio track
/// 1", and asking for track 0 sent the video's decoder a stream id belonging
/// to something else, which it has no reason to honour. Either way the
/// soundtrack menu did nothing whatever, and only while an external file was
/// playing - which is exactly when the second decoder exists.
///
/// Answered by walking up from the message's source, so a message posted from
/// inside the decoder counts as the decoder's. Positive identification rather
/// than excluding the external chains by name: this is the element a stream
/// selection is sent to, so its account of the streams is the only one the
/// rest of this file can speak in.
fn from_video_decoder(msg: &gst::Message) -> bool {
    let mut current = msg.src().cloned();
    while let Some(object) = current {
        if object.name() == crate::pipeline::VIDEO_DECODER {
            return true;
        }
        current = object.parent();
    }
    false
}

/// Seeks through the video branch rather than through the pipeline.
///
/// A bin hands an event to every one of its sinks and reports success only if
/// all of them took it. An output resting on None has a chain that is
/// deliberately fed by nothing, and a sink with an unlinked pad has nowhere to
/// send a seek upstream - so it fails, and takes the whole seek's answer down
/// with it. Resuming a film with the second output on None therefore reported
/// a seek failure while the seek itself had worked.
///
/// The video sink is the right one to ask. A seek travels upstream to the
/// source, and every branch hangs off the same `urisourcebin` - so the flush
/// and the new segment reach the audio the same as before. What it skips is
/// asking a branch that has nothing to answer with.
///
/// External audio and subtitles still need their own, because those chains
/// have sources of their own that this never reaches. See `run_seek`.
///
/// A source that refuses SEGMENT is asked again without it, and the flags
/// that were taken come back so the external chains can match them: one chain
/// in segment mode beside one that is not means EOS never completes.
fn seek_through_video(
    pipeline: &gst::Pipeline,
    flags: gst::SeekFlags,
    target: gst::ClockTime,
) -> Result<gst::SeekFlags, glib::BoolError> {
    let seek = |flags| seek_video_once(pipeline, flags, target);
    match seek(flags) {
        Err(e) if flags.contains(gst::SeekFlags::SEGMENT) => {
            log::warn!("Segment seek refused, looping will not be seamless: {e}");
            let plain = flags - gst::SeekFlags::SEGMENT;
            seek(plain).map(|()| plain)
        }
        result => result.map(|()| flags),
    }
}

fn seek_video_once(
    pipeline: &gst::Pipeline,
    flags: gst::SeekFlags,
    target: gst::ClockTime,
) -> Result<(), glib::BoolError> {
    match pipeline.by_name("vsink") {
        Some(sink) => sink.seek_simple(flags, target),
        None => pipeline.seek_simple(flags, target),
    }
}

/// Why playback stopped on its own.
///
/// The two are worth telling apart because reaching the end is the ordinary
/// close of a film, while failing partway leaves a reason someone needs to
/// read. Anywhere that acts on the end of playback has to decide which it is
/// looking at.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Ended {
    /// The file played to its end.
    Finished,
    /// The pipeline reported an error partway through.
    Failed,
}

/// An in-progress playback: the pipeline, plus the widget its video is
/// drawn into. Single-threaded - every GTK callback runs on the main
/// thread - so `Rc`/`Cell` rather than `Arc`/atomics.
pub struct Playback {
    pipeline: gst::Pipeline,
    /// How this video's position is filed - a Kodi id when Kodi launched us,
    /// otherwise derived from the source itself.
    key: String,
    /// The path Kodi knows the item by, for reporting progress back to it.
    /// Empty when Kodi is not involved.
    kodi_file: String,
    /// The share of a video that counts as watched, from the config, so a
    /// position near the end is dropped rather than saved.
    watched_percent: f64,
    picture: gtk::Picture,
    /// Every stream the file turned out to have, kept from the message that
    /// announced them.
    ///
    /// Switching a subtitle means naming every stream to keep playing, and the
    /// names live here - there is no way to ask an element for its collection
    /// after the fact, so it is caught as it goes past.
    collection: RefCell<Option<gst::StreamCollection>>,
    /// Which of them are playing, by id, from the message that says so. The
    /// list a switch starts from: keep these, drop the subtitle, add the
    /// wanted one.
    selected_streams: RefCell<Vec<String>>,
    /// Which decoded stream feeds which output, and the plumbing between them.
    ///
    /// The record of what each output is playing lives here rather than beside
    /// it, because the pipeline needs the same answer to route by and two
    /// copies would be free to disagree.
    routing: Arc<Mutex<crate::pipeline::AudioRouting>>,
    /// Bumped every time the subtitle changes, so that a probe still waiting
    /// for a stream nobody wants any more does not draw it when it arrives.
    ///
    /// Atomic and shared rather than a `Cell` like everything else here: the
    /// probe that reads it runs on a streaming thread.
    subtitle_switch: Arc<AtomicU64>,
    playing: Cell<bool>,
    last_toggle: Cell<Instant>,
    /// Set when the pipeline reports end-of-stream, so teardown clears the
    /// saved resume position instead of saving one at the very end.
    reached_eos: Cell<bool>,
    /// End-of-stream seeks back to the start instead of ending playback.
    looping: Cell<bool>,
    looped_at: Cell<Option<Instant>>,
    /// Guards against saving twice - teardown can be reached from both the
    /// window closing and playback ending on its own.
    finished: Cell<bool>,
    /// Dropping this removes the bus watch, so it has to outlive playback.
    bus_watch: RefCell<Option<gst::bus::BusWatchGuard>>,
    /// The final report to Kodi, still in flight. Kept so an exit can wait for
    /// it: the thread is detached, and a process that ends first takes the
    /// request with it.
    final_report: RefCell<Option<std::thread::JoinHandle<()>>>,
    /// Where seeking is heading.
    ///
    /// Repeated skips accumulate against this rather than against
    /// `query_position`, which after a flushing seek still reports the old
    /// position for a moment - so asking the pipeline each time makes a
    /// second skip undo the first.
    seek_target: Cell<Option<gst::ClockTime>>,
    /// A flushing seek is in flight. Issuing another before the pipeline has
    /// finished the first is what stalls playback, so they are queued.
    seeking: Cell<bool>,
    /// A seek arrived mid-seek and still needs performing.
    seek_queued: Cell<bool>,
    /// Where scrubbing has traveled to, before any seek is issued.
    ///
    /// Holding a direction moves this and nothing else, so the timeline runs
    /// ahead while the pipeline carries on playing undisturbed. One seek is
    /// performed when scrubbing settles. Seeks are the expensive and fragile
    /// operation here, so the fewer of them a gesture costs, the better.
    scrub: Cell<Option<gst::ClockTime>>,
    /// Where scrubbing began, which is where a tap steps from.
    scrub_origin: Cell<Option<gst::ClockTime>>,
    scrub_started: Cell<Option<Instant>>,
    /// Sign of the direction being held.
    scrub_direction: Cell<f64>,
    /// Whether the hold lasted long enough to actually travel. A press that
    /// ends before it does is a tap, and steps instead.
    scrubbed: Cell<bool>,
}

impl Playback {
    /// Builds the pipeline, seeks to any saved resume position, and starts
    /// playing. `on_ended` fires when the file finishes or errors out.
    ///
    /// Called from exactly one place, and every argument is a different kind
    /// of thing, so grouping them into a struct would only move the same list
    /// somewhere less obvious than the call site.
    #[allow(clippy::too_many_arguments)]
    pub fn start(
        source: &Source,
        primary_audio: Option<&crate::pipeline::AudioSource>,
        secondary_audio: Option<&crate::pipeline::AudioSource>,
        subtitle: Option<&crate::subtitles::SubtitleSource>,
        // Whether the video has any subtitle to offer, which is not the same
        // as one being chosen. The overlay is built either way so that
        // subtitles can be switched on later; see `build_pipeline`.
        offers_subtitles: bool,
        config: &Config,
        resume_ns: Option<u64>,
        key: String,
        kodi_file: String,
        on_ended: impl Fn(Ended) + 'static,
    ) -> Result<Rc<Self>, String> {
        let (pipeline, routing) = build_pipeline(
            source,
            primary_audio,
            secondary_audio,
            subtitle,
            offers_subtitles,
            config,
        )?;

        // gtk4paintablesink renders into a GdkPaintable rather than creating
        // its own window; handing that to a gtk::Picture is what embeds the
        // video as an ordinary widget in a window we own.
        let paintable = pipeline
            .by_name("vsink")
            .ok_or("missing vsink element")?
            .property::<gdk::Paintable>("paintable");

        let playback = Rc::new(Self {
            pipeline: pipeline.clone(),
            key,
            kodi_file,
            watched_percent: config.watched_percent(),
            picture: gtk::Picture::builder()
                .paintable(&paintable)
                .css_classes([VIDEO_CSS_CLASS])
                .build(),
            playing: Cell::new(true),
            last_toggle: Cell::new(Instant::now() - TOGGLE_DEBOUNCE),
            reached_eos: Cell::new(false),
            looping: Cell::new(config.loop_playback),
            looped_at: Cell::new(None),
            finished: Cell::new(false),
            bus_watch: RefCell::new(None),
            collection: RefCell::new(None),
            selected_streams: RefCell::new(Vec::new()),
            routing: routing.clone(),
            subtitle_switch: Arc::new(AtomicU64::new(0)),
            final_report: RefCell::new(None),
            seek_target: Cell::new(None),
            seeking: Cell::new(false),
            seek_queued: Cell::new(false),
            scrub: Cell::new(None),
            scrub_origin: Cell::new(None),
            scrub_started: Cell::new(None),
            scrub_direction: Cell::new(0.0),
            scrubbed: Cell::new(false),
        });

        let bus = pipeline.bus().ok_or("pipeline has no bus")?;
        let on_ended = Rc::new(on_ended);
        let watch = {
            let playback = playback.clone();
            bus.add_watch_local(move |_, msg| {
                use gst::MessageView;
                match msg.view() {
                    // Seamless: the sinks never drain or flush.
                    MessageView::SegmentDone(_) if playback.may_loop() => {
                        if !playback.loop_segment() {
                            playback.loop_flushing();
                        }
                    }
                    // Only when segment mode was not in force: looping was
                    // switched on mid-film, or the source refused SEGMENT.
                    // Costs a short gap; the seek it makes enters segment mode.
                    MessageView::Eos(_) if playback.may_loop() => playback.loop_flushing(),
                    // Looping was switched off while in segment mode, so no EOS
                    // is coming. SegmentDone means the source is done, not the
                    // sinks: over a second is still queued (measured 1.3 s), so
                    // the end waits for it to play out.
                    MessageView::SegmentDone(_) => {
                        let at = playback.pipeline.query_position::<gst::ClockTime>();
                        let left = at
                            .zip(playback.duration())
                            .map(|(at, total)| total.saturating_sub(at))
                            .unwrap_or_default();
                        let playback = playback.clone();
                        let on_ended = on_ended.clone();
                        glib::timeout_add_local_once(left.into(), move || {
                            if playback.finished.get() {
                                return;
                            }
                            if playback.may_loop() {
                                playback.loop_flushing();
                            } else if playback.pipeline.query_position::<gst::ClockTime>() >= at {
                                playback.reached_eos.set(true);
                                on_ended(Ended::Finished);
                            }
                            // Otherwise a seek moved playback back, out of
                            // segment mode, and an ordinary EOS will come.
                        });
                    }
                    MessageView::Eos(_) => {
                        playback.reached_eos.set(true);
                        on_ended(Ended::Finished);
                    }
                    MessageView::Error(err) => {
                        log::error!("Error: {} ({:?})", err.error(), err.debug());
                        on_ended(Ended::Failed);
                    }
                    // Posted when a flushing seek has finished settling.
                    // Also fires after the initial preroll, which harmlessly
                    // finds nothing queued.
                    // Traced because a seek that never settles is what a dead
                    // branch looks like from the outside: a sink that cannot
                    // preroll holds the whole pipeline, and the picture stops.
                    MessageView::Buffering(buffering) => {
                        crate::pipeline::trace(format_args!(
                            "buffering {}% from {}",
                            buffering.percent(),
                            msg.src()
                                .map(|src| src.name().to_string())
                                .unwrap_or_default()
                        ));
                    }
                    MessageView::AsyncDone(_) => {
                        crate::pipeline::trace(format_args!("async done"));
                        playback.seeking.set(false);
                        if playback.seek_queued.replace(false) {
                            playback.run_seek();
                        } else {
                            playback.seek_target.set(None);
                        }
                    }
                    // Caught rather than asked for: an element will not hand
                    // its collection over later, and switching subtitles needs
                    // it to name the streams that carry on playing.
                    MessageView::StreamCollection(announced) if from_video_decoder(msg) => {
                        let announced = announced.stream_collection();
                        // The routing needs it too, to say which track a
                        // stream arriving on a pad actually is.
                        playback
                            .routing
                            .lock()
                            .unwrap()
                            .set_collection(announced.clone());
                        *playback.collection.borrow_mut() = Some(announced);
                    }
                    MessageView::StreamsSelected(chosen) if from_video_decoder(msg) => {
                        *playback.selected_streams.borrow_mut() = chosen
                            .streams()
                            .iter()
                            .filter_map(|stream| stream.stream_id().map(|id| id.to_string()))
                            .collect();
                    }
                    MessageView::Warning(warn) => {
                        log::error!(
                            "Warning [{}]: {} ({:?})",
                            msg.src().map(|s| s.name().to_string()).unwrap_or_default(),
                            warn.error(),
                            warn.debug()
                        );
                    }
                    _ => {}
                }
                glib::ControlFlow::Continue
            })
            .map_err(|e| e.to_string())?
        };
        *playback.bus_watch.borrow_mut() = Some(watch);

        // Preroll before PLAYING so a saved position is applied before
        // anything is visible or audible, rather than jumping after
        // playback has already started.
        pipeline
            .set_state(gst::State::Paused)
            .map_err(|e| format!("Failed to preroll: {e}"))?;
        let _ = pipeline.state(gst::ClockTime::from_seconds(10));

        // Resolved by the caller rather than read here, because where to pick
        // up from depends on who launched us: under Kodi it is Kodi's library
        // that decides, not our own saved position.
        let resume_ns = resume_ns.filter(|ns| *ns > 0);
        // Looping starts in segment mode, before anything plays, so the first
        // loop is as seamless as the rest.
        if resume_ns.is_some() || playback.looping.get() {
            let ns = resume_ns.unwrap_or(0);
            // ACCURATE rather than KEY_UNIT: the latter lands on a keyframe,
            // and with no snap direction that means the keyframe *before* the
            // target. Keyframes are commonly several seconds apart, so
            // resuming a little way into a video snapped back to the one at
            // zero and started it over. Accurate seeking decodes forward from
            // that keyframe to the exact position instead, which costs a
            // moment once at startup and lands where the viewer actually was.
            let target = gst::ClockTime::from_nseconds(ns);
            let flags = match seek_through_video(&pipeline, playback.flushing_flags(), target) {
                Ok(flags) => Some(flags),
                Err(e) if resume_ns.is_some() => return Err(e.to_string()),
                // Only the loop asked for this seek; playing from the top
                // needs none.
                Err(e) => {
                    log::warn!("Could not enter segment mode for looping: {e}");
                    None
                }
            };
            // The same hand delivery every other seek makes, and for the same
            // reason: these chains have sources of their own that a seek
            // through the video never reaches. Without it a resumed film came
            // back where it was left while its separate soundtrack started
            // from the beginning, so the two ran however far apart the resume
            // position was - and a subtitle file did the same, silently.
            if let Some(flags) = flags {
                playback.seek_external_audio(target, flags);
                playback.seek_external_subtitle(target);
            }
        }

        pipeline
            .set_state(gst::State::Playing)
            .map_err(|e| format!("Failed to start playback: {e}"))?;

        // The moment the pipeline is actually running, and where it started
        // from. A resume that goes to the wrong place is one of the harder
        // things to describe from a sofa, and this is the number to compare
        // against whatever the viewer says they saw.
        match resume_ns {
            Some(at) => log::info!(
                "Playback started at {}",
                crate::controls::format_time(gst::ClockTime::from_nseconds(at))
            ),
            None => log::info!("Playback started from the beginning"),
        }

        Ok(playback)
    }

    pub fn widget(&self) -> &gtk::Picture {
        &self.picture
    }

    /// Where playback is, or is about to be. Reporting the seek target while
    /// one is in flight keeps the timeline moving with each press instead of
    /// freezing until the pipeline catches up.
    pub fn position(&self) -> Option<gst::ClockTime> {
        self.scrub
            .get()
            .or_else(|| self.seek_target.get())
            .or_else(|| self.pipeline.query_position::<gst::ClockTime>())
    }

    /// Queried on demand rather than cached at startup: a file whose header
    /// carries no duration only reports one once enough has been parsed.
    pub fn duration(&self) -> Option<gst::ClockTime> {
        self.pipeline.query_duration::<gst::ClockTime>()
    }

    pub fn is_playing(&self) -> bool {
        self.playing.get()
    }

    /// Notes that a direction is being held. Moves nothing by itself.
    ///
    /// Whether this is a tap or a hold is not yet knowable, and guessing is
    /// what made the old behavior unpleasant: it jumped ten seconds on press
    /// and then had to take it back. Nothing moves until either enough time
    /// passes to call it a hold, or the release arrives and calls it a tap.
    pub fn scrub_input(&self, seconds: f64) {
        if self.scrub_started.get().is_none() {
            self.scrub_started.set(Some(Instant::now()));
            self.scrub_origin.set(self.position());
            self.scrubbed.set(false);
        }
        self.scrub_direction.set(seconds.signum());
    }

    /// Advances scrubbing by one frame's worth of travel.
    pub fn scrub_tick(&self, elapsed: Duration) {
        let Some(started) = self.scrub_started.get() else {
            return;
        };
        let held = started.elapsed();
        if held < HOLD_THRESHOLD {
            return;
        }

        let rate = SCRUB_RATES
            .iter()
            .rev()
            .find(|(after, _)| held >= *after)
            .map(|(_, rate)| *rate)
            .unwrap_or(SCRUB_RATES[0].1);

        let Some(from) = self.scrub.get().or_else(|| self.position()) else {
            return;
        };
        let delta = rate * elapsed.as_secs_f64() * self.scrub_direction.get();
        self.scrub.set(Some(self.offset(from, delta)));
        self.scrubbed.set(true);
    }

    pub fn is_scrubbing(&self) -> bool {
        self.scrub_started.get().is_some()
    }

    /// `from` moved by `seconds`, kept inside the file. Landing exactly on
    /// the end would finish it, which is a surprising outcome for scrubbing
    /// forward, so it stops just short.
    fn offset(&self, from: gst::ClockTime, seconds: f64) -> gst::ClockTime {
        let delta = (seconds * gst::ClockTime::SECOND.nseconds() as f64) as i64;
        let mut target = (from.nseconds() as i64).saturating_add(delta).max(0) as u64;
        if let Some(duration) = self.duration() {
            target = target.min(
                duration
                    .nseconds()
                    .saturating_sub(gst::ClockTime::SECOND.nseconds()),
            );
        }
        gst::ClockTime::from_nseconds(target)
    }

    /// Level and mute for one output, adjusted while playing.
    ///
    /// Each branch carries its own `volume` element, so the two outputs are
    /// independent - which is the point, when two people are listening on
    /// different devices. Nothing here touches the machine's own mixer.
    pub fn set_volume(&self, role: &str, level: f64) {
        if let Some(volume) = self.pipeline.by_name(&format!("{role}_volume")) {
            volume.set_property("volume", level.clamp(0.0, 1.0));
        }
    }

    pub fn volume(&self, role: &str) -> Option<f64> {
        self.pipeline
            .by_name(&format!("{role}_volume"))
            .map(|volume| volume.property::<f64>("volume"))
    }

    pub fn set_muted(&self, role: &str, muted: bool) {
        if let Some(volume) = self.pipeline.by_name(&format!("{role}_volume")) {
            volume.set_property("mute", muted);
        }
    }

    pub fn muted(&self, role: &str) -> bool {
        self.pipeline
            .by_name(&format!("{role}_volume"))
            .is_some_and(|volume| volume.property::<bool>("mute"))
    }

    /// Whether this playback has an output for `role` at all: a single-device
    /// setup has no secondary branch, and nothing to adjust.
    pub fn has_output(&self, role: &str) -> bool {
        self.pipeline.by_name(&format!("{role}_volume")).is_some()
    }

    /// Holds one output back, while a film is playing, so it can be lined up
    /// against the picture by ear rather than by arithmetic.
    ///
    /// Takes effect on the next buffer the sink renders, so the change is
    /// heard within a moment without interrupting playback - which is the
    /// point, since the only way to judge a delay is to hear it against
    /// something.
    pub fn set_offset_ms(&self, role: &str, ms: f64) {
        if let Some(sink) = self.pipeline.by_name(&format!("{role}_out")) {
            crate::pipeline::set_offset(&sink, ms);
        }
    }

    /// Holds the picture still while the scrubber is being dragged, and lets
    /// it go afterwards.
    ///
    /// Deliberately not `toggle_pause`: `playing` is left alone, so the
    /// transport button keeps showing what playback will do when the drag
    /// ends, and letting go resumes only if it was running to begin with.
    /// Dragging a playhead while the film carries on underneath it is a fight
    /// between the pointer and the clock.
    pub fn hold_for_scrub(&self) {
        let _ = self.pipeline.set_state(gst::State::Paused);
    }

    pub fn release_from_scrub(&self) {
        if self.playing.get() {
            let _ = self.pipeline.set_state(gst::State::Playing);
        }
    }

    /// Notes where the scrubber has been dragged to, without moving the
    /// pipeline yet.
    ///
    /// Separated from the seek itself so a drag can report where it is going
    /// immediately while the expensive part waits for the pointer to settle.
    /// The readout asks [`Self::position`], which prefers this target, so the
    /// playhead follows the pointer instead of being dragged back to where
    /// playback still is.
    pub fn aim_at(&self, target: gst::ClockTime) {
        self.scrub.set(None);
        self.scrub_started.set(None);
        self.scrubbed.set(false);
        self.seek_target.set(Some(target));
    }

    /// Performs whatever [`Self::aim_at`] last recorded. Goes through the same
    /// queue as everything else, so a drag cannot pile seeks onto a pipeline
    /// still servicing the last one.
    pub fn commit_seek(&self) {
        if self.seek_target.get().is_none() {
            return;
        }
        if self.seeking.get() {
            self.seek_queued.set(true);
        } else {
            self.run_seek();
        }
    }

    /// Performs the one seek the gesture asked for: to wherever scrubbing
    /// traveled, or one step along if it turned out to be a tap.
    pub fn commit_scrub(&self) {
        let scrubbed = self.scrubbed.replace(false);
        let direction = self.scrub_direction.replace(0.0);
        let origin = self.scrub_origin.take();
        let traveled = self.scrub.take();
        self.scrub_started.set(None);

        let target = if scrubbed {
            traveled
        } else {
            origin.map(|origin| self.offset(origin, STEP_SECONDS * direction))
        };
        let Some(target) = target else {
            return;
        };
        self.seek_target.set(Some(target));

        if self.seeking.get() {
            self.seek_queued.set(true);
        } else {
            self.run_seek();
        }
    }
}

/// The GStreamer release that no longer needs the seek workaround below.
const SEEK_WORKAROUND_FIXED_IN: (u32, u32) = (1, 24);

/// Whether each audio sink has to be taken down around a flushing seek.
///
/// With two audio outputs on Linux, a flushing seek silences them for the rest
/// of playback. Taking each sink to NULL before the seek and re-syncing it
/// afterwards avoids it, because the sinks never see the flush - keeping them
/// up through it and restarting after was measured and is markedly worse.
///
/// **This is a GStreamer bug, not ours, and it is fixed upstream in 1.24.**
/// Measured 2026-08-05 by running one binary and one clip across seven
/// environments, recording each output device and reading the audio back
/// rather than asking the pipeline how it thought it was doing:
///
/// | GStreamer | x86_64      | aarch64      |
/// |-----------|-------------|--------------|
/// | 1.20.3    | fails 5/8   | fails 3/3    |
/// | 1.22.0    | fails 2/8   | fails 3/3    |
/// | 1.24.2    | passes 8/8  | -            |
/// | 1.26.2    | -           | passes 11/11 |
///
/// So it is not a 1.22 regression and not specific to the Raspberry Pi: a VM
/// on entirely different hardware reproduces it, and PipeWire's version does
/// not predict it (0.3.65 and 1.2.7 fail; 0.3.48, 1.0.5 and 1.4.2 pass). It is
/// a race - lost far more readily on ARM than x86, and the rate moves with the
/// compositor - which is why the passing cells carry 8 and 11 runs. A clean
/// run of three proves nothing here, and believing one cost three wrong
/// conclusions along the way.
///
/// The mechanism is still unknown, and the version check stands on the
/// measurements rather than on understanding the fault. What was ruled out:
/// buffers keep arriving at the sink pad at full rate carrying real audio,
/// the sink reports rendering them with none dropped, flush events arrive
/// matched at every point down both branches, and the segment and base time
/// match the video branch's - which keeps playing throughout.
///
/// Gated below 1.24 rather than at the versions measured, so anything older
/// and untested - including the 1.18 baseline `Cargo.toml` supports - is
/// covered. Over-applying costs only the seek reporting noted at the call
/// site; under-applying costs the audio.
fn needs_seek_workaround() -> bool {
    if !cfg!(target_os = "linux") {
        return false;
    }
    // The runtime version, not the one built against: the .deb is compiled
    // once and runs on whatever GStreamer the machine provides.
    let (major, minor, _, _) = gst::version();
    seek_workaround_applies(major, minor)
}

/// Split out from [`needs_seek_workaround`] so the boundary itself can be
/// tested. Getting this comparison backwards would be silent on a developer
/// machine with a new GStreamer and would cost every Debian 12 user their
/// audio.
fn seek_workaround_applies(major: u32, minor: u32) -> bool {
    (major, minor) < SEEK_WORKAROUND_FIXED_IN
}

impl Playback {
    /// Hands a seek straight to each external audio file's own source.
    ///
    /// Only needed alongside the Linux workaround above, which is the one case
    /// where the ordinary route - upstream from the sinks - is closed. The
    /// same flags as the pipeline seek, so the two branches land in the same
    /// place by the same rules rather than nearly.
    fn seek_external_audio(&self, target: gst::ClockTime, flags: gst::SeekFlags) -> bool {
        let mut all_taken = true;
        for index in 0.. {
            let name = format!("{}{index}", crate::pipeline::EXTERNAL_AUDIO_DECODER);
            let Some(source) = self.pipeline.by_name(&name) else {
                // Numbered from zero without gaps, so the first miss is the end.
                crate::pipeline::trace(format_args!(
                    "seek: {index} external chain(s) seeked to {target}"
                ));
                break;
            };
            let seek = gst::event::Seek::new(
                1.0,
                flags,
                gst::SeekType::Set,
                target,
                gst::SeekType::None,
                gst::ClockTime::NONE,
            );
            let taken = source.send_event(seek);
            crate::pipeline::trace(format_args!(
                "seek: {name} to {target} ({flags:?}) -> taken={taken}"
            ));
            if !taken {
                log::error!("Failed to seek the external audio source {name}");
                all_taken = false;
            }
        }
        all_taken
    }

    /// The flags for a seek that flushes: SEGMENT added while looping, or a
    /// user seek would quietly take playback out of segment mode.
    fn flushing_flags(&self) -> gst::SeekFlags {
        let flags = gst::SeekFlags::FLUSH | gst::SeekFlags::ACCURATE;
        match self.looping.get() {
            true => flags | gst::SeekFlags::SEGMENT,
            false => flags,
        }
    }

    /// Looping is on, and the last loop actually played something. An end
    /// straight after it would otherwise spin forever.
    fn may_loop(&self) -> bool {
        let ok = self.looping.get()
            && self
                .looped_at
                .get()
                .is_none_or(|at| at.elapsed() >= Duration::from_secs(1));
        if ok {
            self.looped_at.set(Some(Instant::now()));
            log::info!("Playback reached the end, looping");
            crate::pipeline::trace(format_args!(
                "loop: running time {:?}, position {:?}",
                self.pipeline.current_running_time(),
                self.pipeline.query_position::<gst::ClockTime>()
            ));
        }
        ok
    }

    /// Back to the start without flushing: the new segment queues behind the
    /// old one, so running time carries on and the sinks hear no gap.
    ///
    /// Not through `run_seek`: nothing flushes, so the Linux sink workaround
    /// has nothing to dodge, and no AsyncDone follows to clear `seeking`. The
    /// subtitle chain gets its usual flushing seek, which flushes only the
    /// overlay's text pad.
    fn loop_segment(&self) -> bool {
        let flags = gst::SeekFlags::SEGMENT | gst::SeekFlags::ACCURATE;
        let target = gst::ClockTime::ZERO;
        if let Err(e) = seek_video_once(&self.pipeline, flags, target) {
            log::warn!("Loop seek refused, falling back to a flushing one: {e}");
            return false;
        }
        let taken = self.seek_external_audio(target, flags);
        self.seek_external_subtitle(target);
        taken
    }

    /// The ordinary seek path, which also (re)enters segment mode.
    fn loop_flushing(&self) {
        self.aim_at(gst::ClockTime::ZERO);
        self.commit_seek();
    }

    /// Sends a seek to the subtitle chain, which has a source of its own.
    ///
    /// The same hand delivery the external audio needs, and for the same
    /// reason: this chain is fed by its own source rather than by the video's,
    /// so a seek sent through the pipeline does not reliably reach it. Without
    /// this the subtitles carry on from where they were while the picture
    /// moves, which reads as them being wrong rather than merely behind.
    fn seek_external_subtitle(&self, target: gst::ClockTime) {
        let Some(source) = self
            .pipeline
            .by_name(crate::pipeline::EXTERNAL_SUBTITLE_SOURCE)
        else {
            return;
        };
        let seek = gst::event::Seek::new(
            1.0,
            gst::SeekFlags::FLUSH | gst::SeekFlags::ACCURATE,
            gst::SeekType::Set,
            target,
            gst::SeekType::None,
            gst::ClockTime::NONE,
        );
        if !source.send_event(seek) {
            log::error!("Failed to seek the subtitle source");
        }
    }

    fn run_seek(&self) {
        let Some(target) = self.seek_target.get() else {
            return;
        };

        // ACCURATE rather than KEY_UNIT. Landing on a keyframe is cheaper, but
        // it lands on the keyframe *before* the target, so the playhead settles
        // behind where it was sent - every time. How far behind depends on the
        // encode: barely visible with keyframes two seconds apart, glaring with
        // eight. SNAP_NEAREST was tried first and only halves it, because the
        // nearest keyframe is still not the place that was asked for.
        //
        // The cost is decoding forward from that keyframe, which is why this
        // was avoided originally. It is paid once per gesture rather than per
        // press: holding a direction moves the target alone, and a single seek
        // is issued when it settles.
        let workaround = needs_seek_workaround();

        if workaround {
            for role in ["primary", "secondary"] {
                if let Some(sink) = self.pipeline.by_name(&format!("{role}_out")) {
                    let _ = sink.set_state(gst::State::Null);
                }
            }
        }

        // One per gesture rather than one per press - a held direction moves
        // the target and issues a single seek when it settles - so this is not
        // the flood it looks like. It is also the event behind the open Linux
        // bug where the audio does not come back, so a report of that has the
        // seek and whatever followed it in the same file.
        log::info!(
            "Seeking to {}",
            crate::controls::format_time(gst::ClockTime::from_nseconds(target.nseconds()))
        );

        let result = seek_through_video(&self.pipeline, self.flushing_flags(), target);
        let flags = *result.as_ref().unwrap_or(&self.flushing_flags());

        // Unconditional, not part of the workaround above. Measured on the Pi
        // on 2026-08-10: an external file goes silent on the first seek with
        // the workaround on *and* off, so the seek is not reaching its source
        // by the ordinary upstream route either way. An embedded track is
        // unaffected because it shares the video's source, which the seek does
        // reach. Seeking the same target twice is harmless - both branches are
        // being sent to the same place.
        self.seek_external_audio(target, flags);
        self.seek_external_subtitle(target);

        if workaround {
            for role in ["primary", "secondary"] {
                if let Some(sink) = self.pipeline.by_name(&format!("{role}_out")) {
                    let _ = sink.sync_state_with_parent();
                }
            }
            // With a sink in NULL the pipeline cannot report the seek as
            // handled, even though it takes effect through the video branch,
            // so the result says nothing here and reporting it would print a
            // failure on every skip. That cost is why the workaround is gated
            // rather than unconditional: on a GStreamer that does not need it,
            // a genuine seek failure is reported again.
            self.seeking.set(true);
            return;
        }

        match result {
            Ok(_) => self.seeking.set(true),
            Err(e) => {
                log::error!("Seek failed: {e}");
                self.seek_target.set(None);
            }
        }
    }

    pub fn set_looping(&self, on: bool) {
        self.looping.set(on);
    }

    pub fn toggle_pause(&self) {
        if self.last_toggle.get().elapsed() < TOGGLE_DEBOUNCE {
            return;
        }
        self.last_toggle.set(Instant::now());

        if self.playing.get() {
            let _ = self.pipeline.set_state(gst::State::Paused);
        } else {
            let _ = self.pipeline.set_state(gst::State::Playing);
        }
        // Tracked rather than read back from the pipeline: state changes are
        // asynchronous, so a quick second toggle could observe a stale state
        // and issue the wrong transition, leaving playback stuck.
        self.playing.set(!self.playing.get());

        // Discrete, and therefore worth a line each. The progress reports on
        // the timer are not logged at all: one every few seconds for the
        // length of a film would bury everything else in the file.
        log::info!(
            "Playback {} at {}",
            match self.playing.get() {
                true => "resumed",
                false => "paused",
            },
            self.position()
                .map(crate::controls::format_time)
                .unwrap_or_else(|| "an unknown position".to_string())
        );

        // Pausing is the clearest signal that someone has stopped watching,
        // so it is worth a report of its own rather than waiting for the timer.
        self.report_to_kodi();
    }

    /// Tells Kodi where playback has reached, if Kodi launched us.
    ///
    /// Called often - on a timer, and whenever playback pauses or stops - so
    /// that a film abandoned without closing the player cleanly still leaves
    /// Kodi's library close to right. The call itself is made on a thread and
    /// cannot block playback.
    pub fn report_to_kodi(&self) {
        if self.kodi_file.is_empty() {
            return;
        }
        let (Some(position), Some(duration)) = (
            self.pipeline.query_position::<gst::ClockTime>(),
            self.pipeline.query_duration::<gst::ClockTime>(),
        ) else {
            return;
        };
        crate::kodi::report_position(&self.kodi_file, position.nseconds(), duration.nseconds());
    }

    /// Persist (or clear) the resume position and tear the pipeline down.
    /// Idempotent.
    pub fn stop(&self) {
        if self.finished.replace(true) {
            return;
        }

        // Which of the two ways a film ends, and where. Watched to the end
        // clears the resume point and stopping part-way writes one, so this
        // is the line that explains whichever of those a viewer then finds.
        match self.reached_eos.get() {
            true => log::info!("Playback reached the end"),
            false => log::info!(
                "Playback stopped at {}",
                self.position()
                    .map(crate::controls::format_time)
                    .unwrap_or_else(|| "an unknown position".to_string())
            ),
        }

        if self.reached_eos.get() {
            clear_position(&self.key);
            // Watched to the end, which Kodi records as a play rather than a
            // resume point. Reported as the full duration so it crosses the
            // same threshold Kodi's own player uses.
            if !self.kodi_file.is_empty()
                && let Some(duration) = self.pipeline.query_duration::<gst::ClockTime>()
            {
                log::info!("Telling Kodi the video was watched to the end");
                *self.final_report.borrow_mut() = crate::kodi::report_position(
                    &self.kodi_file,
                    duration.nseconds(),
                    duration.nseconds(),
                );
            }
        } else if let Some(position) = self.pipeline.query_position::<gst::ClockTime>()
            && position.nseconds() > 0
        {
            save_position(
                &self.key,
                position.nseconds(),
                self.pipeline
                    .query_duration::<gst::ClockTime>()
                    .map(|d| d.nseconds())
                    .unwrap_or(0),
                self.watched_percent,
            );
            self.report_to_kodi();
        }

        let _ = self.pipeline.set_state(gst::State::Null);
        self.bus_watch.borrow_mut().take();
    }

    /// Changes which subtitle is showing, without stopping the film.
    ///
    /// Three cases that look alike and are not. An embedded one is a matter of
    /// telling `decodebin3` to decode a different stream. An external one is a
    /// small source chain of its own, which has to be built, attached and then
    /// sent to where the film already is - a branch added part-way through
    /// starts at zero, and would otherwise play the opening titles' subtitles
    /// over the middle of the film. Off is neither: nothing is selected and
    /// nothing is attached.
    ///
    /// The overlay's `subtitle_sink` takes one source at a time, so whatever
    /// was feeding it is always taken away first, whichever kind it was.
    ///
    /// Drawing stops here and starts again only once the new subtitle has
    /// something to draw. None of the three cases is instant - a stream has to
    /// be selected and decoded, or a source built and seeked to where the film
    /// already is - and the line already on screen would otherwise sit there
    /// for the rest of its duration in the language somebody just changed
    /// away from, which reads as a switch that did nothing.
    pub fn set_subtitle(&self, subtitle: Option<&SubtitleSource>) -> Result<(), String> {
        log::info!(
            "Switching subtitles to {}",
            match subtitle {
                Some(subtitle) => format!("{subtitle:?}"),
                None => "off".to_string(),
            }
        );
        let Some(overlay) = self.pipeline.by_name("suboverlay") else {
            // No overlay means the film offered no subtitles when it opened,
            // and nothing can be switched on that was never there.
            return Ok(());
        };

        overlay.set_property("silent", true);
        // Claimed before anything is torn down, so that a switch made while an
        // earlier one is still coming disowns it rather than racing it.
        let mark = self.subtitle_switch.fetch_add(1, Ordering::Relaxed) + 1;

        self.detach_external_subtitle();

        // Everything currently playing except the subtitles, which is what all
        // three cases start from.
        let mut keep: Vec<String> = {
            let collection = self.collection.borrow();
            self.selected_streams
                .borrow()
                .iter()
                .filter(|id| !is_text(collection.as_ref(), id))
                .cloned()
                .collect()
        };

        if let Some(SubtitleSource::Embedded(index)) = subtitle {
            let id = self
                .text_stream_id(*index)
                .ok_or_else(|| format!("The file has no subtitle track {index}"))?;
            keep.push(id);
        }

        // Sent even when nothing was added: that is how a subtitle stops being
        // decoded when subtitles are turned off.
        if !keep.is_empty() {
            let _ = self.select_streams(&keep);
        }

        if let Some(SubtitleSource::Uri(uri)) = subtitle {
            crate::pipeline::attach_external_subtitle(&self.pipeline, &overlay, uri)?;
            // In step with the picture rather than starting from the beginning.
            if let Some(position) = self.position() {
                self.seek_external_subtitle(position);
            }
        }

        // Off stays off: it is already silent, and there is nothing coming to
        // turn it back on for.
        if subtitle.is_some() {
            self.draw_when_subtitle_arrives(&overlay, mark);
        }
        Ok(())
    }

    /// Draws subtitles again as soon as the newly chosen one reaches the
    /// overlay.
    ///
    /// A one-shot pad probe rather than a timer, because how long a subtitle
    /// takes to start depends on where it comes from and where the film is: a
    /// stream inside the file, a file on disk and one fetched from a media
    /// server are not alike, and a delay long enough for the slowest of them
    /// would be a blank gap in all the others.
    ///
    /// The property is set from the main loop rather than from the probe.
    /// `subtitleoverlay` reconfigures its internal chain when `silent`
    /// changes, and asking it to do that from inside a probe on its own sink
    /// pad is asking for a deadlock.
    fn draw_when_subtitle_arrives(&self, overlay: &gst::Element, mark: u64) {
        let Some(pad) = overlay.static_pad("subtitle_sink") else {
            return;
        };
        let switch = self.subtitle_switch.clone();
        let overlay = overlay.clone();
        pad.add_probe(gst::PadProbeType::BUFFER, move |_, _| {
            let switch = switch.clone();
            let overlay = overlay.clone();
            glib::idle_add_once(move || {
                // Switched again, or turned off by hand, while this was
                // waiting. The buffer belongs to a subtitle nobody is asking
                // for now, and drawing it would undo what they did ask for.
                if switch.load(Ordering::Relaxed) == mark {
                    overlay.set_property("silent", false);
                }
            });
            gst::PadProbeReturn::Remove
        });
    }

    /// Takes down the external subtitle chain, if there is one.
    ///
    /// Set to NULL before being removed: an element taken out of a running
    /// pipeline while still playing leaves its thread mid-push, and the pad it
    /// was pushing into is about to be linked to something else.
    fn detach_external_subtitle(&self) {
        for name in [
            crate::pipeline::EXTERNAL_SUBTITLE_SOURCE,
            crate::pipeline::EXTERNAL_SUBTITLE_PARSER,
        ] {
            if let Some(element) = self.pipeline.by_name(name) {
                let _ = element.set_state(gst::State::Null);
                let _ = self.pipeline.remove(&element);
            }
        }
    }

    /// The stream id of the nth subtitle inside the file.
    fn text_stream_id(&self, index: u32) -> Option<String> {
        let collection = self.collection.borrow();
        let collection = collection.as_ref()?;
        collection
            .iter()
            .filter(|stream| stream.stream_type().contains(gst::StreamType::TEXT))
            .nth(index as usize)
            .and_then(|stream| stream.stream_id().map(|id| id.to_string()))
    }

    /// The stream id of the nth audio track inside the file.
    fn audio_stream_id(&self, index: u32) -> Option<String> {
        let collection = self.collection.borrow();
        let collection = collection.as_ref()?;
        collection
            .iter()
            .filter(|stream| stream.stream_type().contains(gst::StreamType::AUDIO))
            .nth(index as usize)
            .and_then(|stream| stream.stream_id().map(|id| id.to_string()))
    }

    /// How many audio tracks the file offers.
    pub fn audio_track_count(&self) -> u32 {
        let collection = self.collection.borrow();
        collection.as_ref().map_or(0, |collection| {
            collection
                .iter()
                .filter(|stream| stream.stream_type().contains(gst::StreamType::AUDIO))
                .count() as u32
        })
    }

    /// What an output is playing: a track inside the file, an external file,
    /// or nothing.
    pub fn playing_on(&self, role: &str) -> Option<Playing> {
        self.routing.lock().unwrap().wanted_by(role).cloned()
    }

    /// Puts one output onto a track inside the film, or onto nothing, without
    /// stopping playback.
    ///
    /// Every case goes through here: a plain switch, both outputs arriving on
    /// one track, an output leaving a shared track for one of its own, and an
    /// output being turned off entirely. They are one operation rather than
    /// four because the routing is told what each output should be playing and
    /// then made to agree with itself - see [`crate::pipeline::AudioRouting`].
    /// The selection sent here only decides what gets *decoded*; which output
    /// hears what is settled afterwards, by the routing.
    ///
    /// The order matters and is the one thing here that is easy to get wrong.
    /// The intent is recorded first, so that a stream arriving because of this
    /// very selection finds an output already waiting for it. Recording it
    /// afterwards would leave the pad to arrive at a routing that had never
    /// heard of it, which is the shape of the subtitle bug in `de2e116`.
    pub fn set_audio(&self, role: &str, playing: Option<Playing>) -> Result<(), String> {
        // A change made while the film is running, as opposed to the choices
        // logged when it opened. Both matter and they answer different
        // questions: this one is what somebody did, not what was decided for
        // them.
        log::info!(
            "Switching the {role} soundtrack to {}",
            match &playing {
                Some(playing) => format!("{playing:?}"),
                None => "nothing".to_string(),
            }
        );
        // Nothing is seeked here, deliberately. An external file's chain is
        // kept walking by a branch of its own for as long as no output is
        // drawing from it - see `pipeline::attach_pacer` - so coming back to
        // it is a plain relink, and it is already where the film is. Seeking
        // it instead was tried and froze the picture for as long as the file
        // took to refill.
        let tracks = {
            let mut routing = self.routing.lock().unwrap();
            routing.want(role, playing);
            // Before the selection rather than after it, and this is what
            // makes a switch the selection cannot answer take effect at all -
            // see `AudioRouting::settle` for the three of them. It is also
            // what links the branch the seek below has to pass through.
            routing.settle(role);
            routing.wanted_tracks()
        };

        crate::pipeline::trace(format_args!(
            "set_audio {role}: position={:?}",
            self.position()
        ));

        // Everything that carries on playing, plus every audio track some
        // output now wants. Built from the outputs rather than from
        // `selected_streams`, which says which streams are playing and not
        // which output each one is for - and lists a shared track only once.
        let mut keep: Vec<String> = {
            let collection = self.collection.borrow();
            self.selected_streams
                .borrow()
                .iter()
                .filter(|id| !is_audio(collection.as_ref(), id))
                .cloned()
                .collect()
        };
        for track in tracks {
            match self.audio_stream_id(track) {
                Some(id) => keep.push(id),
                None => return Err(format!("The file has no audio track {track}")),
            }
        }

        // An empty selection is not sent. Asking for nothing at all is not the
        // way to stop decoding one track of several, and with both outputs off
        // there is nothing to ask for anyway.
        if keep.is_empty() {
            return Ok(());
        }
        self.select_streams(&keep)
    }

    /// Asks the video's decoder for exactly these streams and no others.
    ///
    /// Sent to the decoder by name rather than to the pipeline. A pipeline
    /// hands an upstream event to every sink, and one that cannot pass it on
    /// makes the whole answer false - which an output resting on None does,
    /// since its chain is deliberately left unlinked. See [`VIDEO_DECODER`].
    fn select_streams(&self, keep: &[String]) -> Result<(), String> {
        let decoder = self
            .pipeline
            .by_name(crate::pipeline::VIDEO_DECODER)
            .ok_or("The pipeline has no video decoder to select streams on")?;
        let ids: Vec<&str> = keep.iter().map(String::as_str).collect();
        crate::pipeline::trace(format_args!("select_streams {ids:?}"));
        if !decoder.send_event(gst::event::SelectStreams::new(&ids)) {
            return Err("The decoder refused the stream selection".into());
        }
        Ok(())
    }

    /// Steps one output to the next audio track in the file, wrapping round.
    ///
    /// The shortcut behind `A` and `S`, kept while the choosers are built. It
    /// no longer steps over the other output's track: landing both on one is a
    /// case the routing handles like any other.
    pub fn cycle_audio(&self, role: &str) -> Result<u32, String> {
        let count = self.audio_track_count();
        if count == 0 {
            return Err("The file offers no audio tracks".into());
        }
        let next = match self.playing_on(role) {
            Some(Playing::Track(current)) => (current + 1) % count,
            // An output on a file or turned off starts from the beginning
            // rather than refusing, which is what makes the key a way back to
            // the film's own audio.
            _ => 0,
        };
        self.set_audio(role, Some(Playing::Track(next)))?;
        Ok(next)
    }

    /// Whether there are subtitles to turn on and off right now.
    ///
    /// The overlay alone stopped being the answer. It is built whenever the
    /// video offers a subtitle rather than only when one was chosen, so that
    /// they can be switched on later - which means it is often sitting there
    /// with nothing feeding it. Asking whether anything is attached is what
    /// keeps the button from offering to show what is not there.
    pub fn has_subtitles(&self) -> bool {
        self.pipeline
            .by_name("suboverlay")
            .and_then(|overlay| overlay.static_pad("subtitle_sink"))
            .is_some_and(|pad| pad.is_linked())
    }

    /// Turns subtitles on or off mid-playback, returning whether they are now
    /// showing. Does nothing, and reports false, when there are none.
    ///
    /// `subtitleoverlay`'s property is `silent`, and its blurb reads "Whether
    /// to show subtitles", which is backwards: silent means *not* drawn. It
    /// takes effect on the next frame, so nothing is rebuilt or re-prerolled
    /// and the picture never stutters.
    pub fn toggle_subtitles(&self) -> bool {
        let Some(overlay) = self.pipeline.by_name("suboverlay") else {
            return false;
        };
        // Disowns any switch still waiting for its first line. Turning them
        // off by hand while one was on its way would otherwise be undone the
        // moment it landed.
        self.subtitle_switch.fetch_add(1, Ordering::Relaxed);
        // Named for what the property means rather than what it is called.
        // Flipping it makes the new state the opposite of this, which is the
        // same value again: what was hidden is now showing.
        let was_hidden = overlay.property::<bool>("silent");
        overlay.set_property("silent", !was_hidden);
        was_hidden
    }

    /// Whether subtitles are currently drawn.
    pub fn subtitles_showing(&self) -> bool {
        self.pipeline
            .by_name("suboverlay")
            .is_some_and(|overlay| !overlay.property::<bool>("silent"))
    }

    /// Waits for the last report to Kodi to finish, for a caller that is about
    /// to end the process. Bounded by the socket timeout in [`crate::kodi`],
    /// and does nothing at all when Kodi is not involved.
    pub fn finish_reporting(&self) {
        if let Some(handle) = self.final_report.borrow_mut().take() {
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::gst;
    use super::gst::prelude::*;
    use super::{from_video_decoder, seek_workaround_applies};

    /// A message posted by an element of the given name, which is all
    /// [`from_video_decoder`] looks at.
    fn message_from(name: &str) -> (gst::Element, gst::Message) {
        gst::init().expect("GStreamer initialises");
        let element = gst::ElementFactory::make("identity")
            .name(name)
            .build()
            .expect("identity is a core element");
        let message = gst::message::Eos::builder().src(&element).build();
        // The element is returned so it outlives the message's weak reference
        // to it, which is what the walk up the parents reads.
        (element, message)
    }

    #[test]
    fn the_videos_own_decoder_is_recognised() {
        let (_element, message) = message_from(crate::pipeline::VIDEO_DECODER);
        assert!(from_video_decoder(&message));
    }

    /// The whole point: a separate soundtrack's decoder announces its streams
    /// onto the same bus, and taking them was what stopped the in-playback
    /// soundtrack menu working at all.
    #[test]
    fn an_external_audio_decoder_is_not() {
        let (_element, message) =
            message_from(&format!("{}0", crate::pipeline::EXTERNAL_AUDIO_DECODER));
        assert!(!from_video_decoder(&message));
    }

    #[test]
    fn a_message_from_inside_the_video_decoder_counts_as_its_own() {
        gst::init().expect("GStreamer initialises");
        let decoder = gst::Bin::builder()
            .name(crate::pipeline::VIDEO_DECODER)
            .build();
        let inner = gst::ElementFactory::make("identity")
            .name("parsebin0")
            .build()
            .expect("identity is a core element");
        decoder.add(&inner).expect("the bin takes it");
        let message = gst::message::Eos::builder().src(&inner).build();
        assert!(from_video_decoder(&message));
    }

    #[test]
    fn workaround_covers_the_versions_measured_broken() {
        // Measured failing: see the table on `needs_seek_workaround`.
        assert!(seek_workaround_applies(1, 20));
        assert!(seek_workaround_applies(1, 22));
        // Older than anything tested, and older than the supported baseline.
        assert!(seek_workaround_applies(1, 18));
        assert!(seek_workaround_applies(0, 11));
    }

    #[test]
    fn workaround_is_skipped_where_measured_healthy() {
        assert!(!seek_workaround_applies(1, 24));
        assert!(!seek_workaround_applies(1, 26));
        // A future major release must not silently fall back into it.
        assert!(!seek_workaround_applies(2, 0));
    }

    #[test]
    fn the_boundary_is_exactly_at_the_fixed_release() {
        assert!(seek_workaround_applies(1, 23));
        assert!(!seek_workaround_applies(1, 24));
    }
}

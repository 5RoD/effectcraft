use super::*;

impl EffectcraftApp {
    // ---------------------------------------------------------------- playback

    pub fn play(&mut self, now: f64) {
        let sc = self.session.prefs.preview.current;
        self.play_with(now, sc);
    }

    /// Start the preview of a Preview panel shortcut (its range, play-from, rate, skip,
    /// resolution, loop, caching, full screen and include options).
    pub fn play_with(&mut self, now: f64, sc: effectcraft_engine::preview::PreviewShortcut) {
        self.audio = None;
        self.scrub = None;
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.audio_open = None;
        }
        let Some(c) = self.session.active_comp_arc() else { return };
        let preset = self.session.prefs.preview.get(sc).clone();
        let plan = effectcraft_engine::preview::plan(&preset, &c, self.session.time());
        let fr = c.frame_rate;
        if plan.video {
            self.session.set_time(fr.tick_of(plan.first));
        }
        let restore_max = preset.full_screen.then_some(self.ui.maximized);
        let viewer = panels::viewers::active_panel(self);
        if preset.full_screen && self.ui.dock.is_docked(viewer) {
            self.ui.maximized = Some(viewer);
        }
        self.playback = Playback {
            playing: true,
            start_wall: now,
            start_time: fr.tick_of(plan.first),
            start_frame: plan.first,
            shown: 0,
            waiting: false,
            fps: plan.fps,
            shortcut: sc,
            plan: Some(plan),
            caching: plan.cache_first && plan.video,
            res: preset.resolution.factor(preset.custom_resolution),
            adaptive: None,
            overlays: preset.include_overlays,
            layer_controls: preset.include_layer_controls,
            restore_max,
            audio_frame: (!plan.video).then_some(plan.first),
            audio_held: false,
            silent_project: None,
            starting: false,
            starting_since: now,
            first_cached: None,
            shown_at: Default::default(),
            pace: 0.0,
            pace_acc: None,
            paced_at: None,
        };
        if !self.playback.caching {
            if plan.video {
                let audible = self.audio_plays();
                self.playback.audio_held = audible;
                self.playback.starting = audible;
            } else {
                self.start_audio(fr.tick_of(plan.first));
            }
        }
    }

    /// The preview includes audio and the comp has something audible.
    pub(super) fn audio_plays(&self) -> bool {
        let (Some(pl), Some(cid)) = (self.playback.plan, self.session.active_comp_id()) else { return false };
        pl.audio && effectcraft_engine::render::audio::comp_has_audio(&self.session.project, cid)
    }

    /// Start audio preview from comp time `t` when [`Self::audio_plays`] and an output device
    /// opens.
    pub(super) fn start_audio(&mut self, t: Tick) {
        self.audio = None;
        self.scrub = None;
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.audio_open = None;
        }
        self.meter.clipped = [false; 2];
        let (Some(pl), Some(cid)) = (self.playback.plan, self.session.active_comp_id()) else { return };
        let Some(c) = self.session.project.comp_arc(cid).filter(|_| self.audio_plays()) else { return };
        let out = audio::AudioOutput::from_prefs(&self.session.prefs);
        let mix = self.session.prefs.audio.preview_sample_rate;
        let fr = c.frame_rate;
        let timing = (t, fr.tick_of(pl.start), fr.tick_of(pl.end.saturating_add(1)));
        let speed = pl.fps / fr.as_f64();
        #[cfg(not(target_arch = "wasm32"))]
        {
            let Some(factory) = self.hooks.audio_device.clone() else { return };
            let source = self.render_source();
            match audio::opening::Opening::new(factory, out, &self.session.project, cid, None, move |device| {
                let feed = std::sync::Arc::new(audio::AudioFeed::suspended());
                audio::AudioPlayback::start_with_feed(device, source, cid, timing, pl.looping, mix, speed, feed).map(audio::opening::Opened::Playback)
            }) {
                Ok(opening) => self.audio_open = Some(opening),
                Err(error) => {
                    log::warn!("audio preview: {error}");
                    self.ui.status = format!("Audio preview: {error}");
                }
            }
        }
        #[cfg(target_arch = "wasm32")]
        {
            let Some(dev) = self.hooks.audio_device.as_ref().and_then(|f| f(&out)) else { return };
            match audio::AudioPlayback::start_at_speed(dev, self.render_source(), cid, timing.0, timing.1, timing.2, pl.looping, mix, speed) {
                Ok(a) => self.audio = Some(a),
                Err(e) => log::warn!("audio preview: {e}"),
            }
        }
    }

    /// Audio scrubbing: play the frame of `comp` at `t` (see [`audio::AudioScrub`]), opening the
    /// output on first use. Silent comps and missing devices do nothing.
    pub fn scrub_audio(&mut self, comp: ItemId, t: Tick, now: f64) {
        if self.playback.playing || !effectcraft_engine::render::audio::comp_has_audio(&self.session.project, comp) {
            return;
        }
        if self.scrub.is_none() {
            let out = audio::AudioOutput::from_prefs(&self.session.prefs);
            #[cfg(not(target_arch = "wasm32"))]
            {
                let mix = self.session.prefs.audio.preview_sample_rate;
                if let Some(opening) = &mut self.audio_open
                    && opening.scrub.is_some()
                    && opening.context_current(&self.session.project, Some(comp), &out)
                {
                    opening.scrub = Some((t, mix, now));
                    return;
                }
                self.audio_open = None;
                let Some(factory) = self.hooks.audio_device.clone() else { return };
                match audio::opening::Opening::new(factory, out, &self.session.project, comp, Some((t, mix, now)), move |device| {
                    audio::AudioScrub::open(device, now).map(audio::opening::Opened::Scrub)
                }) {
                    Ok(opening) => self.audio_open = Some(opening),
                    Err(error) => {
                        log::warn!("audio scrubbing: {error}");
                        self.ui.status = format!("Audio scrubbing: {error}");
                    }
                }
                return;
            }
            #[cfg(target_arch = "wasm32")]
            {
                let Some(dev) = self.hooks.audio_device.as_ref().and_then(|f| f(&out)) else { return };
                match audio::AudioScrub::open(dev, now) {
                    Ok(s) => self.scrub = Some(s),
                    Err(e) => {
                        log::warn!("audio scrubbing: {e}");
                        self.ui.status = format!("Audio scrubbing: {e}");
                        return;
                    }
                }
            }
        }
        let src = self.render_source();
        let mix = self.session.prefs.audio.preview_sample_rate;
        if let Some(s) = &mut self.scrub {
            s.play(&src, comp, t, mix, now);
        }
        self.check_scrub_error();
    }

    pub fn stop(&mut self) {
        let was = std::mem::replace(&mut self.playback.playing, false);
        self.audio = None;
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.audio_open = None;
        }
        self.playback.caching = false;
        self.playback.starting = false;
        if !was {
            return;
        }
        if let Some(m) = self.playback.restore_max.take() {
            self.ui.maximized = m;
        }
        let Some(pl) = self.playback.plan else { return };
        let move_time = self.session.prefs.preview.get(self.playback.shortcut).move_time_to_preview_time;
        if !move_time {
            self.session.set_time(pl.origin);
        } else if let Some(f) = self.playback.audio_frame
            && let Some(c) = self.session.active_comp()
        {
            let t = c.frame_rate.tick_of(f);
            self.session.set_time(t);
        }
    }

    pub fn toggle_play(&mut self, now: f64) {
        let sc = self.session.prefs.preview.current;
        self.toggle_play_with(now, sc);
    }

    /// A preview shortcut pressed: start its preview, or stop the running one. While Cache
    /// Before Playback is still rendering, "If caching, play cached frames" plays what is
    /// cached so far instead of stopping.
    pub fn toggle_play_with(&mut self, now: f64, sc: effectcraft_engine::preview::PreviewShortcut) {
        if !self.playback.playing {
            self.play_with(now, sc);
            return;
        }
        if self.playback.caching && self.session.prefs.preview.get(self.playback.shortcut).play_cached_frames && self.play_cached(now) {
            return;
        }
        self.stop();
    }

    /// Cut the caching preview down to the frames cached from its first frame on and play them.
    fn play_cached(&mut self, now: f64) -> bool {
        let (Some(mut pl), Some(cid)) = (self.playback.plan, self.session.active_comp_id()) else { return false };
        let scale = self.viewer_shown.as_ref().map(|(_, k)| k.scale as f64 / 1000.0).unwrap_or(1.0);
        let series = self.frame_series(cid, scale);
        let mut last = None;
        let mut f = pl.first;
        while f <= pl.end && self.frames.is_cached(&FrameKey { frame: f, ..series }) {
            last = Some(f);
            f += pl.step;
        }
        let Some(last) = last else { return false };
        pl.end = last;
        pl.start = pl.first;
        self.playback.plan = Some(pl);
        self.playback.caching = false;
        self.playback.start_wall = now;
        self.playback.start_frame = pl.first;
        let t = self.session.active_comp().map(|c| c.frame_rate.tick_of(pl.first)).unwrap_or_default();
        self.start_audio(t);
        true
    }

    /// A preview plays with Video off in the Preview panel (audio only): the current time stays
    /// put, so the viewer and Timeline say so instead of looking stuck (#1118). The frame under
    /// the audible sample, when one is known.
    pub fn video_preview_off(&self) -> Option<Option<i64>> {
        let p = self.playback.plan.filter(|_| self.playback.playing)?;
        (!p.video).then_some(self.playback.audio_frame)
    }

    /// The viewer shows grids, guides and safe margins (hidden while a preview without
    /// Include Overlays plays).
    pub fn overlays_visible(&self) -> bool {
        !self.playback.playing || self.playback.overlays
    }

    /// The viewer shows layer handles and paths (View ▸ Show Layer Controls, and Include Layer
    /// Controls while a preview plays).
    pub fn layer_controls_visible(&self) -> bool {
        self.ui.viewer.show_layer_controls && (!self.playback.playing || self.playback.layer_controls)
    }
}

impl EffectcraftApp {
    pub(crate) fn check_scrub_context(&mut self) {
        #[cfg(not(target_arch = "wasm32"))]
        if self.audio_open.as_ref().is_some_and(|opening| {
            !opening.context_current(&self.session.project, self.session.active_comp_id(), &audio::AudioOutput::from_prefs(&self.session.prefs))
                || opening.scrub.is_some() == self.playback.playing
        }) {
            self.audio_open = None;
        }
        if self.scrub.as_ref().is_some_and(|scrub| !scrub.context_current(&self.session.project, self.session.active_comp_id())) {
            self.scrub = None;
        }
    }

    pub(crate) fn check_scrub_error(&mut self) {
        if let Some(error) = self.scrub.as_mut().and_then(audio::AudioScrub::take_error) {
            log::warn!("audio scrubbing: {error}");
            self.ui.status = format!("Audio scrubbing: {error}");
            self.scrub = None;
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn poll_audio_open(&mut self, ctx: &egui::Context) {
        let Some(opening) = &self.audio_open else { return };
        // Opening deadlines and playback use the app clock, including logic-only ticks.
        let now = self.now;
        // A slow driver must not play an old scrub after the user has stopped dragging.
        if opening.scrub.is_some_and(|(_, _, used)| now - used > 1.0) {
            self.audio_open = None;
            return;
        }
        let Some(result) = opening.poll() else {
            ctx.request_repaint_after(std::time::Duration::from_millis(5));
            return;
        };
        let Some(opening) = self.audio_open.take() else { return };
        self.playback.start_wall = now;
        self.playback.waiting = false;
        match result {
            Ok(Some(audio::opening::Opened::Playback(playback))) => {
                playback.feed.resume();
                self.audio = Some(playback);
            }
            Ok(Some(audio::opening::Opened::Scrub(mut scrub))) => {
                if let (Some((time, mix, used)), Some(comp)) = (opening.scrub, self.session.active_comp_id()) {
                    scrub.play(&self.render_source(), comp, time, mix, used);
                    self.scrub = Some(scrub);
                    self.check_scrub_error();
                }
            }
            Ok(None) => {}
            Err(error) => {
                log::warn!("audio output: {error}");
                self.ui.status = format!("Audio output: {error}");
            }
        }
        ctx.request_repaint();
    }
}

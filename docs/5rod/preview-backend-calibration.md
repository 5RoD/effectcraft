# Backend calibration during previews

Auto mode measures CPU and GPU rendering to choose the faster path. Previously, it also
rendered a visible frame on the slower path every 49 selections. In the recorded 1440p120
production runs, those periodic CPU frames coincided with most holds longer than 20 ms.
For the three runs after the video staging improvement, 20 of 20, 18 of 18 and 19 of 20
such holds ended when a CPU frame became available. This is evidence about those traces,
not an isolated measurement of CPU execution time or a guarantee about other projects.

During active preview playback, Auto now defers CPU calibration if the GPU is faster or
the paths have not yet been compared. It continues recording actual GPU frame costs.
A previously measured faster CPU can still win, and GPU decline/recovery retains the
normal fallback and periodic retry behavior. If real GPU costs rise above the measured
CPU cost, the choice can move to the CPU during playback.

Paused rendering and Cache Before Playback still calibrate both paths. The policy applies
only to the active preview's composition, content, scale and render options. Background
work for another series, readback rendering and export retain normal calibration. It
uses the existing render pool and timing history; no additional worker threads or caches
are introduced.

Native display GPU timing uses bounded completion callbacks rather than waiting after every
active playback frame. At most two completion callbacks are pending per shared compositor. The normal host
submissions/polling deliver the callback, as described by
[`Queue::on_submitted_work_done`](https://docs.rs/wgpu/30.0.0/wgpu/struct.Queue.html#method.on_submitted_work_done).
Its elapsed time includes submission, queue and callback-delivery latency; it is not an
isolated GPU kernel measurement. Paused and precaching timing still waits as before.
The serial preview frame worker also checks capacity before submitting another display
frame, including urgent frames. Unknown or slow work keeps one submission outstanding;
measured work faster than one 60 Hz UI frame (about 16.67 ms) permits two. When capacity is
full, the worker drains completed work before preparing another frame. This provides
backpressure for GPU-heavy effects while allowing CPU preparation and fast GPU work to
overlap. It introduces no additional worker threads.
Weak device/profiler owners avoid retaining a closing compositor. Reset, bounded-history
replacement and GPU decline invalidate earlier samples, so late completions cannot restore
old measurements or clear a newer failure. Existing scoped allocation checks and the host's
GPU retirement handling still govern frame publication.

Completions of live prefetch frames farther ahead than the next frame coalesce their cache
progress repaint request over 100 ms. The preview's existing display deadlines continue
to schedule visible frames. Urgent, current, next, paused, precaching and other-series
completions retain immediate repaint requests.

An uncalibrated preview initially favors an eligible GPU. CPU calibration resumes when
paused or preparing a cached preview. This trades a comparison during playback for a
steadier display path; it does not establish that the initial choice is optimal for every
small composition. Unsupported GPU frames still use the existing CPU fallback.

Deterministic regressions cover continuous GPU preview selection, paused calibration,
known CPU winners, GPU decline and recovery, changing costs, unchanged readback decisions,
and routing for active, paused, precaching and unrelated frame series. Production speed
acceptance requires paired release-build playback runs with the same settings.

The first production candidate deferred CPU exploration while retaining the per-frame GPU
wait. Its three alternating 1440p120 comparisons regressed median cadence from 113.32 to
99.50 frames/s (12.2% slower), despite removing the periodic CPU frames and reducing private
memory. Its p99 hold improved from 27.23 to 24.86 ms, while p95 worsened. It was not accepted
for installation. The completion-callback revision requires a new full gate and production
comparison before any speed claim or adoption.

The callback-only revision recovered most average cadence: three paired runs measured
112.49 → 110.39 frames/s, p99 holds 28.55 → 18.95 ms and approximately 22% lower CPU use.
A separate full-resolution Bloom interaction diagnostic nevertheless found control replies
of 149–388 ms against 14–23 ms before it. That revision was also not adopted. Submission
backpressure and repaint coalescing require new paired cadence and interaction validation.

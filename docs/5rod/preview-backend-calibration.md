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
are introduced. GPU timing still waits for completion, as before this change.

An uncalibrated preview initially favors an eligible GPU. CPU calibration resumes when
paused or preparing a cached preview. This trades a comparison during playback for a
steadier display path; it does not establish that the initial choice is optimal for every
small composition. Unsupported GPU frames still use the existing CPU fallback.

Deterministic regressions cover continuous GPU preview selection, paused calibration,
known CPU winners, GPU decline and recovery, changing costs, unchanged readback decisions,
and routing for active, paused, precaching and unrelated frame series. Production speed
acceptance requires paired release-build playback runs with the same settings.

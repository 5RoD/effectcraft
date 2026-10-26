# Audio startup and the prefetch window

A preview that cannot keep real time holds audio while it fills its frame cache.
Prefetch reserves one usable slot for the viewer's next urgent frame, but the
startup check previously required the entire usable capacity. It could therefore
wait for a frame outside the range prefetch was allowed to request.

The startup check now uses the same reachable window, with a minimum of one
frame. An empty cache still holds audio, and incomplete scheduled frames still
hold it. The one-frame case releases audio once the current frame is ready.
This changes the preview's readiness decision, not its requested frame rate or
rendering quality.

The regression `held_audio_uses_the_reachable_prefetch_window_even_when_preview_is_slow`
starts a real video/audio preview plan with a synthetic Tone layer, records a
slow presentation history, invokes the actual prefetch scheduler and simulates
its cache completions. Usable capacities of 1, 2 and 4 frames cover the minimum
and reserved-slot boundaries. It also verifies the raw cache budget's existing
10% headroom and checks that all scheduled frames must complete before release.

With identical test assertions, the old guard failed at capacity 2 after every
requestable frame had been cached; the corrected guard passes all three cases.
The test supplies no audio output hook and opens no device or native window.
It does not measure startup latency, native audiovisual synchronization or
sustained 120 fps playback. Those require a fresh production build and separate
runtime checks; full-suite acceptance of this candidate is still pending.

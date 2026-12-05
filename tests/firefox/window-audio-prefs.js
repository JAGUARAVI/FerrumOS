// Audio-gate preferences, appended to the disposable profile's user.js by
// tests/firefox/window_image.py when the image is built with audio.  They are
// scoped to the audio image: the default window/profile keeps
// media.cubeb.backend=null.
user_pref("ferrum.window.audio", "m1");
// Firefox 160 on Linux has a cubeb PulseAudio backend.  The previous value
// ("null") came from the headless milestone, where audio was not exercised.
user_pref("media.cubeb.backend", "pulse");
// The gate has no input device, so the page's autoplay must not be blocked by
// the user-gesture policy.  This changes no media decoder or output path.
user_pref("media.autoplay.default", 0);
user_pref("media.autoplay.blocking_policy", 0);
user_pref("media.autoplay.block-webaudio", false);
user_pref("media.autoplay.allow-muted", true);
user_pref("media.volume_scale", "1.0");
user_pref("media.hardware-video-decoding.enabled", false);
// The content process reads the WAV and the PulseAudio cookie through the
// broker.  The audio file, cookie and the staged libpulse tree are the only
// additions.
user_pref("security.sandbox.content.read_path_whitelist",
          "/disk/fonts/,/disk/etc/fonts/,/disk/etc/fonts.conf,/tmp/fc-cache/,/disk/window-page.html,/disk/window-audio.html,/disk/window-audio-headless.html,/disk/firefox-audio.wav,/disk/etc/pulse-cookie,/tmp/pulse/,/disk/lib/");
user_pref("security.sandbox.content.write_path_whitelist",
          "/tmp/fc-cache/,/tmp/cache/");

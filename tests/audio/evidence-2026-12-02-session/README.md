# Unprivileged DM session audio evidence (2026-12-02)

Command:

```sh
export PATH=$HOME/.cargo/bin:/usr/sbin:$PATH
QEMU_SLOTS=1 TEST_TMPDIR=/tmp/opencode/audio-session make test-audio-session
```

Result: exit 0, 118 s, BIOS q35, Intel HDA, QEMU WAV audiodev, TCG.

Proven path:

- greeter -> real libpam `pam_unix` -> kernel session -> logind:
  `DM-AUTH-OK user=ferrum uid=1000`, `DM-LOGIND-SESSION id=1 uid=1000`,
  `LOGINCTL-SESSIONS count=1`;
- installed `audio-session.desktop` starts `/bin/audiosession` as uid 1000
  (`AUDIO-SESSION-START uid=1000 gid=1000`);
- `/dev/audio`, `/dev/audioctl`, `/dev/snd/controlC0`, `pcmC0D0p`,
  `pcmC0D0c` and `timer` stat as `mode=0666 uid=0 gid=0` and open as uid 1000;
- second `pcmC0D0p`/`pcmC0D0c` opens return `EBUSY` -16; a second
  `/dev/audio` open succeeds (software mixer);
- native `/bin/pulseaudio` reports
  `PULSE-SERVER-READY ... uid=1000 gid=1000`, and the real host libpulse and
  libasound probes report `uid=1000 gid=1000`;
- WAV analysis: 1,751,980 bytes, 44.1 kHz stereo S16, peak 16382; libpulse
  25% amplitude 0.100 / mute 0.016 / `pa_simple` 0.733; libasound 25%
  amplitude 0.061 / mute 0.015.

Files:

- `serial.txt`: full guest serial stream (single copy).
- `analysis.json`: gate result and WAV metrics.

Non-claims: BIOS DM gate only; static root:root 0666 policy (no udev,
`audio` group, ACL, seat assignment or logind device revocation); capture is
the sink monitor, not an ADC/microphone; QEMU TCG only, no physical-hardware
audio validation.

# Microphone forwarding

The client sends its default Windows **communications capture device** to an
explicit render endpoint on the server. A virtual audio cable exposes that stream
as a normal Windows recording device, so applications can use WASAPI or browser
`getUserMedia` without an application-specific hook.

The demo uses VB-CABLE in the VM: server output goes to `Speakers (VB-Audio Virtual
Cable)` and applications record `CABLE Output`. The VM's original App Sandbox
speaker remains the default output. VB-CABLE is an installed lab dependency; it
is not bundled with this repository. A distributable product still needs its own
virtual microphone driver or an appropriate redistribution agreement.

## Session behavior

- Microphone starts **off**, including on reconnect. Only the client button can
  enable it. `--microphone-device` selects an explicit local device; otherwise
  Windows' current communications default is opened at enable time.
- Removing the device, changing the communications default, or losing the
  connection stops capture. Another device is never opened silently. Enable
  again to use the newly selected default.
- Control changes carry a monotonically increasing epoch. Codec resets have
  separate generations, and audio packets have contiguous sample positions.
  Stale control, stale audio, out-of-order audio and data without an enabled
  lease are rejected.
- Disable releases the local capture interface and clears pending audio. The
  server clears its queue and resets WASAPI on its event-driven render thread.
  A control acknowledgement is not a physical playback-completion timestamp.
- A third authenticated Hyper-V socket shares the visual session's fresh nonce.
  Closing the visual session shuts down and joins the microphone workers. The
  server never falls back to its default speakers when ingress is unavailable.
- Capture/render follow WASAPI events; transport follows queue notifications.
  There is no pacing timer. Activation/pairing/write timeouts are failure bounds.
- Format is 48 kHz stereo PCM16, transmitted as 128 kbit/s Opus in 5 ms packets.
  Queues have a 100 ms ceiling and do not wait to fill. Diagnostics contain
  device state, sample counts and peak level, never microphone samples.

The current demo has one selected ingress device per host process. Device picker,
per-session driver isolation, long-duration clock drift compensation and acoustic
echo cancellation are not implemented. Browser applications may apply their own
echo cancellation. The recording fixture stores audio in browser memory only.

## Reproduction and evidence (2026-10-05)

Build `anyremote-app-client`, `anyremote-app-host`, and `audio_probe` in
`target/gpu-pipeline`. Start the demo with `-MicrophoneEndpoint` identifying the
virtual cable's **render** endpoint. `examples/microphone-fixture.html` provides
recording, a level meter and playback. Enable the client microphone, allow the
browser recording request, speak, stop, and play the recording.

`scripts/Test-LabMicrophone.ps1` uses a quiet 440 Hz process tone instead of
ambient microphone audio. It exercises the real client capture/encoder/socket,
server decoder/renderer, virtual cable and VM WASAPI recorder. The hidden client
runs on a never-activated host desktop; no host input is injected.

`artifacts/microphone-20261005/test-2/result.json` passed default-off, forwarding,
disable/release, re-enable without backlog, nine rapid toggles and disconnect.
The VM recorded peak 678 PCM16 units and a 440 Hz component of 256 units in the
first second. All following one-second blocks had peak 1 after disable.
Re-enable without source audio peaked at 3; after disconnect it peaked at 1.
The fresh visible client again reported zero captured samples and microphone off.
These are deterministic signal tests, not a claim that a physical microphone's
voice quality or removal behavior has been exercised on every device.

The 110 client and 86 host unit tests passed, including control bounds, epoch and
generation rejection, contiguous samples, default-off and failure revocation.

References: [WASAPI capture](https://learn.microsoft.com/en-us/windows/win32/coreaudio/capturing-a-stream),
[VB-CABLE](https://vb-audio.com/Cable/).

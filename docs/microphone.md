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
per-session driver isolation and long-duration clock drift compensation are not
implemented. AnyRemote uses local Windows/driver voice processing where available;
it does not yet supply its own software echo canceller when the device lacks one.
Browser applications may apply additional processing. The recording fixture stores
audio in browser memory only.

## Processing ownership

The local microphone requests `AudioCategory_Communications` with system effects
enabled (`AUDCLNT_STREAMOPTIONS_NONE`). Windows and the device driver choose their
available voice processing, respecting the user's device settings. The default
does not request RAW or disable local noise suppression, gain control, beamforming
or echo cancellation. Selecting the category makes these capabilities available;
it does not establish that every effect exists on every device. Windows may also
apply its configured communications-volume behavior while the microphone is open.

The remote virtual-microphone render stream still requests RAW to avoid adding
another processing stage. Normal client speaker playback keeps system processing.
AnyRemote does not stack its own voice filters over the local device's filters,
change global device settings, or configure arbitrary third-party applications.
The goal is to use local capabilities, with processing done close to the physical
microphone and speakers. The remote test page disables its own voice effects so
that the result of local processing can be evaluated.

Only `AUDCLNT_E_RAW_MODE_UNSUPPORTED` permits a retry with system processing, on
a new audio client. Privacy, device and format failures remain errors. The client
shows `Mic: on (sys)` only if the remote virtual ingress used this fallback.
Local system processing is the intended default and displays `Mic: on`. The
status JSON records `capture_info` and `remote.endpoint_info`, including the
requested processing policy, RAW
acceptance, fallback reason, stream/mix formats, rate/channel conversion, buffer
capacity and the audio effects reported at open. An unavailable effects query is
reported as unknown, never as an empty list. These are opening snapshots; they
do not establish the absence of fixed hardware processing or track later changes
in driver settings. RAW itself can retain endpoint-specific always-on processing.

The transport remains 48 kHz stereo PCM16 encoded as 128 kbit/s Opus, 5 ms per
packet. WASAPI performs any necessary format conversion at the device boundary;
AnyRemote does not insert a second software resampler. Shared streams request
the higher-quality Windows resampler when conversion is needed. Buffer capacity
is not a prebuffer target or a measured end-to-end latency.

The browser fixture explicitly requests `echoCancellation`, `noiseSuppression`
and `autoGainControl` off, including when switching to CABLE Output. It requests
48 kHz stereo and displays the actual track settings and recording codec. If the
browser reports an effect still enabled, recording stops. Missing settings remain
explicitly unknown. Failure to find CABLE Output also stops recording, instead of
silently testing another microphone. The meter requests the track's sample rate
and runs on a separate analysis branch; it does not feed the recorder or speakers.
MediaRecorder compression and audio-return compression are retained, so recorded
playback still includes more codec generations than one-way microphone delivery.

`audio_probe inspect-device [--endpoint ID]` initializes an endpoint using the
local communications policy and prints diagnostics without starting it or reading
microphone samples. `--processing raw` inspects virtual ingress; `--processing
system` inspects uncategorized system processing. `capture-device` records RAW
diagnostic samples so the measurement tool does not add another voice filter.

References: [RAW stream option](https://learn.microsoft.com/en-us/windows/win32/api/audioclient/ne-audioclient-audclnt_streamoptions),
[audio effects discovery](https://learn.microsoft.com/en-us/windows/win32/api/audioclient/nf-audioclient-iaudioeffectsmanager-getaudioeffects),
[shared-mode conversion](https://learn.microsoft.com/en-us/windows/win32/coreaudio/audclnt-streamflags-xxx-constants),
[Windows processing categories](https://learn.microsoft.com/en-us/windows-hardware/drivers/audio/audio-signal-processing-modes).

### Endpoint inspection (2026-10-06)

The earlier RAW-policy inspection found a 44.1 kHz stereo engine format for the
host communications microphone. It rejected RAW; the fallback reported an empty Windows
effects list. Its stream requires one rate conversion to 48 kHz. Both VM VB-CABLE
endpoints use 48 kHz stereo, accept RAW and report empty effects lists; no rate
or channel conversion is needed at those two WASAPI boundaries. Evidence is in
`artifacts/microphone-20261006/{host-endpoint,vm-endpoints}.json`. This does not
inspect VB-CABLE's internal processing or prove physical microphone voice quality.

The 2026-10-06 build passed 123 client, 99 host and one probe unit test.
`artifacts/microphone-20261006/transport-test/result.json` passed all six existing
end-to-end cases with the RAW virtual-cable path (forwarded peak 670 PCM16 units;
re-enable without backlog peak 3; disconnected peak 1). Seven isolated JavaScript
fixture checks passed device switching, explicit effect constraints, rejected
constraints, missing cable, unknown settings and meter-failure cleanup. Those
checks exercise the page logic with mocked browser APIs; actual browser settings
and physical voice quality remain visible for the user's recording test.

The subsequent local-processing build uses the communications category by default.
`artifacts/microphone-20261006/host-communications.json` confirms that the physical
default endpoint accepts it without a RAW request or fallback. Windows still
reports an empty effects list on this device; this is not evidence that software
noise suppression or AEC is active. The build passed the same 223 Rust tests and
all six transport cases in `communications-test/result.json` (tone peak 664,
re-enable peak 3, disconnected peak 1). This deterministic transport test uses a
process tone; the physical endpoint check initializes without recording samples.

## Reproduction and evidence (2026-10-05)

The later QUIC impairment run in
`artifacts/network-multiwindow-20261006/mic20b/result.json` passed all six cases
with 20±5 ms delay, 0.1% random loss and 20 Mbps in each direction. The forwarded
tone peaked at 661 PCM16 units; re-enable without backlog peaked at 3 and
disconnect silence at 1. Remote ingress accepted RAW at 48 kHz stereo with no
WASAPI rate/channel conversion or reported effects. The source was a process
tone, not a physical microphone. Voice quality and real device removal/default
device changes remain manual acceptance cases.

An independent VM process-tree audio test used a 440 Hz child of the selected
process while an unrelated process played 880 Hz. Measured components were
630.74 and 0.178 (about 71 dB apart). This verifies process-tree selection,
not two simultaneous real calls (`audio-isolation.json` in the same directory).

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

// PCM16LE mono analyzer for synthetic sources; defaults to the fixture's 440/880 Hz.
// Reads evidence only. No audio playback, device access or external dependencies.
import fs from 'node:fs';
import path from 'node:path';
import assert from 'node:assert/strict';
import { fileURLToPath } from 'node:url';

const TONES = [440, 880];

const db = amplitude => amplitude > 0 ? 20 * Math.log10(amplitude) : null;
const rounded = value => value === null ? null : Number(value.toFixed(8));

function samplesFromPcm(buffer) {
    if (buffer.length % 2) throw Error('PCM16LE has an incomplete sample');
    const samples = new Float64Array(buffer.length / 2);
    for (let i = 0; i < samples.length; i++) samples[i] = buffer.readInt16LE(i * 2) / 32768;
    return samples;
}

function toneAmplitude(samples, sampleRate, frequency, mean) {
    let real = 0;
    let imaginary = 0;
    let weight = 0;
    for (let i = 0; i < samples.length; i++) {
        const window = 0.5 - 0.5 * Math.cos(2 * Math.PI * i / (samples.length - 1));
        const phase = 2 * Math.PI * frequency * i / sampleRate;
        const value = (samples[i] - mean) * window;
        real += value * Math.cos(phase);
        imaginary -= value * Math.sin(phase);
        weight += window;
    }
    // Compensate the Hann coherent gain; result is sine peak amplitude (full scale = 1).
    return 2 * Math.hypot(real, imaginary) / weight;
}

export function analyzePcm(buffer, { sampleRate = 48000, windowSeconds = 1, trimSeconds = 0.5, startSeconds, tones: frequencies = TONES } = {}) {
    if (!Number.isFinite(sampleRate) || sampleRate <= 0) throw Error('sampleRate must be positive');
    if (!Array.isArray(frequencies) || !frequencies.length || frequencies.some(value => !Number.isFinite(value))) {
        throw Error('tones must be a nonempty array of finite frequencies');
    }
    const offToneFrequencies = [...new Set(frequencies.flatMap(frequency => [frequency - 20, frequency + 20]))];
    // The neighboring diagnostic bins must also be valid; checking only the tones permits aliasing.
    if ([...frequencies, ...offToneFrequencies].some(frequency => frequency <= 0 || frequency >= sampleRate / 2)) {
        throw Error('tones and their +/-20 Hz diagnostic bins must be above 0 and below Nyquist (sampleRate / 2)');
    }
    if (!Number.isFinite(windowSeconds) || windowSeconds <= 0) throw Error('windowSeconds must be positive');
    if (!Number.isFinite(trimSeconds) || trimSeconds < 0) throw Error('trimSeconds must be nonnegative');
    const samples = samplesFromPcm(buffer);
    const count = Math.round(windowSeconds * sampleRate);
    const trim = Math.ceil(trimSeconds * sampleRate);
    if (count < 4 || samples.length < count + 2 * trim) throw Error('Capture is too short for the requested window and excluded edges');
    const start = startSeconds === undefined
        ? Math.floor((samples.length - count) / 2) : Math.round(startSeconds * sampleRate);
    if (!Number.isFinite(start) || start < trim || start + count > samples.length - trim) {
        throw Error('Analysis window overlaps excluded capture edges');
    }
    const selected = samples.subarray(start, start + count);
    let total = 0;
    let squares = 0;
    let peak = 0;
    let clipped = 0;
    for (const value of selected) {
        total += value;
        squares += value * value;
        peak = Math.max(peak, Math.abs(value));
        if (value >= 32767 / 32768 || value <= -1) clipped++;
    }
    const mean = total / count;
    const tones = frequencies.map(frequencyHz => {
        const amplitude = toneAmplitude(selected, sampleRate, frequencyHz, mean);
        return { frequencyHz, peakAmplitude: rounded(amplitude), dbfs: rounded(db(amplitude)) };
    });
    const offTone = offToneFrequencies.map(frequencyHz => ({ frequencyHz,
        dbfs: rounded(db(toneAmplitude(selected, sampleRate, frequencyHz, mean))) }));
    const blocks = [];
    const blockSize = Math.round(sampleRate / 10);
    for (let i = 0; i < samples.length; i += blockSize) {
        const end = Math.min(samples.length, i + blockSize);
        let sum = 0;
        for (let j = i; j < end; j++) sum += samples[j] * samples[j];
        blocks.push(rounded(Math.sqrt(sum / (end - i))));
    }
    return {
        encoding: 'pcm16le', channels: 1, sampleRate, bytes: buffer.length, samples: samples.length,
        durationSeconds: samples.length / sampleRate,
        window: { startSeconds: start / sampleRate, durationSeconds: count / sampleRate,
            excludedEdgeSeconds: trimSeconds, function: 'Hann', amplitudeNormalization: 'sine_peak_full_scale_1' },
        dc: rounded(mean), rms: rounded(Math.sqrt(squares / count)), peak: rounded(peak), clippedSamples: clipped,
        tones, offToneBins: offTone, fullCaptureRms100ms: blocks,
    };
}

function transportEvidence(pcmPath, sampleRate, eventsPath) {
    const match = /^audio-(.+)\.pcm$/.exec(path.basename(pcmPath));
    const source = eventsPath || path.join(path.dirname(pcmPath), 'host-events.jsonl');
    if (!match || !fs.existsSync(source)) return { checked: false, reason: 'No matching host-events.jsonl / audio-ID.pcm name' };
    const id = match[1];
    const events = fs.readFileSync(source, 'utf8').split(/\r?\n/).filter(Boolean).map(line => JSON.parse(line));
    return { checked: true, eventsFile: path.resolve(source),
        ...validateTransport(events, id, sampleRate, fs.statSync(pcmPath).size) };
}

function validateTransport(events, id, sampleRate, pcmBytes) {
    const issues = [];
    const commands = [];
    let activeConnection;
    events.forEach((event, index) => {
        if (event.event === 'connected') activeConnection = event.connection;
        if (event.event === 'disconnected' && event.connection === activeConnection) activeConnection = undefined;
        if (event.event === 'command' && String(event.command?.id) === id) {
            // Original host logs recorded connection changes but omitted connection on commands.
            // Preserve those logs and identify whether attribution was recorded or reconstructed.
            commands.push({ command: event.command, index, activeConnection,
                connection: event.connection ?? activeConnection,
                connectionSource: event.connection === undefined ? 'inferred_timeline' : 'recorded' });
        }
    });
    if (commands.length !== 1) issues.push(`Expected one audio-start command, found ${commands.length} commands with this id`);
    const start = commands.length === 1 ? commands[0] : undefined;
    const command = start?.command;
    const commandConnection = start?.connection;
    if (start) {
        if (command.op !== 'audio-start') issues.push(`Matching command is ${command.op}, not audio-start`);
        if (!Number.isInteger(commandConnection) || commandConnection <= 0) issues.push('Start command has no known TCP connection generation');
        if (start.connectionSource === 'recorded' && start.activeConnection !== undefined
                && commandConnection !== start.activeConnection) issues.push('Recorded command connection disagrees with connection timeline');
    }
    const received = events.filter(event => event.event === 'received' && String(event.message?.id) === id);
    const chunks = received.filter(event => event.message?.type === 'audio');
    const responses = received.filter(event => event.message?.type === 'response');
    const connections = [...new Set(chunks.map(event => event.connection))];
    if (!chunks.length) issues.push('No received audio chunks');
    if (connections.length !== 1) issues.push('Audio spans zero or multiple TCP connection generations');
    if (start && chunks.some(event => event.connection !== commandConnection)) issues.push('Audio arrived on a different connection than the start command');
    if (start && chunks.length && events.indexOf(chunks[0]) < start.index) issues.push('Audio arrived before the start command');
    let frames = 0;
    let bytes = 0;
    chunks.forEach((event, index) => {
        const chunk = event.message;
        if (chunk.sequence !== index + 1) issues.push(`Chunk ${index + 1} sequence is ${chunk.sequence}`);
        if (chunk.encoding !== 'pcm16le' || chunk.channels !== 1 || chunk.sampleRate !== sampleRate) {
            issues.push(`Chunk ${index + 1} format does not match analyzer settings`);
        }
        if (!Number.isInteger(chunk.frames) || chunk.frames <= 0 || chunk.mediaBytes !== chunk.frames * 2) {
            issues.push(`Chunk ${index + 1} frame / byte count mismatch`);
        }
        frames += chunk.frames || 0;
        bytes += chunk.mediaBytes || 0;
    });
    if (bytes !== pcmBytes) issues.push('Concatenated PCM size differs from logged chunk bytes');
    if (responses.length !== 1) issues.push(`Expected one completion response, found ${responses.length}`);
    const response = responses[0]?.message;
    const completion = response?.result;
    if (completion) {
        if (response.ok === false || completion.ok === false) issues.push('Capture reported failure');
        if (completion.frames !== frames || completion.chunks !== chunks.length) issues.push('Completion totals differ from received chunks');
        if (completion.reason !== 'duration_complete') issues.push(`Capture ended with ${completion.reason}`);
        if (!connections.includes(responses[0].connection)) issues.push('Completion arrived on a different connection generation');
        if (start && responses[0].connection !== commandConnection) issues.push('Completion arrived on a different connection than the start command');
        if (chunks.length && events.indexOf(responses[0]) < events.indexOf(chunks.at(-1))) issues.push('Completion arrived before the final audio chunk');
    } else issues.push('Completion response has no result');
    const duration = command?.durationSeconds ?? command?.duration ?? 10;
    if (command?.op === 'audio-start' && frames !== duration * sampleRate) issues.push('Sample count differs from requested duration');
    return { id, connections, commandConnection, commandConnectionSource: start?.connectionSource,
        receivedChunks: chunks.length, receivedFrames: frames, receivedBytes: bytes,
        command, completion, complete: issues.length === 0, issues };
}

function selfTest() {
    const rate = 48000;
    function generate(a, b, edges = false) {
        const buffer = Buffer.alloc(rate * 4 * 2);
        for (let i = 0; i < rate * 4; i++) {
            let sample = a * Math.sin(2 * Math.PI * 440 * i / rate) + b * Math.sin(2 * Math.PI * 880 * i / rate);
            if (edges && (i < rate / 2 || i >= rate * 3.5)) sample = 0.8;
            buffer.writeInt16LE(Math.round(sample * 32767), i * 2);
        }
        return buffer;
    }
    const mixed = analyzePcm(generate(0.25, 0.125, true));
    assert.ok(Math.abs(mixed.tones[0].peakAmplitude - 0.25) < 0.00005);
    assert.ok(Math.abs(mixed.tones[1].peakAmplitude - 0.125) < 0.00005);
    assert.ok(Math.abs(mixed.rms - Math.hypot(0.25, 0.125) / Math.SQRT2) < 0.00005);
    const alpha = analyzePcm(generate(0.25, 0));
    assert.ok(alpha.tones[1].peakAmplitude < 0.00001);
    const beta = analyzePcm(generate(0, 0.25));
    assert.ok(beta.tones[0].peakAmplitude < 0.00001);
    assert.equal(analyzePcm(generate(0, 0)).rms, 0);
    assert.throws(() => analyzePcm(Buffer.alloc(3)), /incomplete/);
    assert.throws(() => analyzePcm(Buffer.alloc(rate * 2)), /too short/);

    const microphone = Buffer.alloc(rate * 3 * 2);
    for (let i = 0; i < rate * 3; i++) {
        microphone.writeInt16LE(Math.round(0.2 * 32767 * Math.sin(2 * Math.PI * 660 * i / rate)), i * 2);
    }
    const micAnalysis = analyzePcm(microphone, { tones: [440, 660, 880] });
    assert.deepEqual(micAnalysis.tones.map(tone => tone.frequencyHz), [440, 660, 880]);
    assert.ok(Math.abs(micAnalysis.tones[1].peakAmplitude - 0.2) < 0.00005);
    assert.ok(micAnalysis.tones[0].peakAmplitude < 0.00001 && micAnalysis.tones[2].peakAmplitude < 0.00001);
    assert.ok(Math.abs(micAnalysis.rms - 0.2 / Math.SQRT2) < 0.00005);
    assert.deepEqual(micAnalysis.offToneBins.map(bin => bin.frequencyHz), [420, 460, 640, 680, 860, 900]);
    assert.throws(() => analyzePcm(microphone, { tones: [] }), /nonempty array/);
    assert.throws(() => analyzePcm(microphone, { tones: [NaN] }), /finite frequencies/);
    assert.throws(() => analyzePcm(microphone, { tones: [20] }), /diagnostic bins/);
    assert.throws(() => analyzePcm(microphone, { tones: [660], sampleRate: 1320 }), /Nyquist/);
    assert.throws(() => analyzePcm(microphone, { tones: [660], sampleRate: 1360 }), /Nyquist/);
    assert.throws(() => analyzePcm(microphone, { sampleRate: 1800 }), /Nyquist/);

    const connected = { event: 'connected', connection: 1 };
    const command = { event: 'command', command: { id: 'test', op: 'audio-start', durationSeconds: 3 } };
    const chunk = { event: 'received', connection: 1, message: { type: 'audio', id: 'test',
        sequence: 1, encoding: 'pcm16le', channels: 1, sampleRate: rate, frames: rate * 3, mediaBytes: rate * 6 } };
    const response = { event: 'received', connection: 1, message: { type: 'response', id: 'test', ok: true,
        result: { frames: rate * 3, chunks: 1, reason: 'duration_complete' } } };
    const verify = entries => validateTransport(entries, 'test', rate, rate * 6);
    const reject = (entries, issue) => {
        const result = verify(entries);
        assert.equal(result.complete, false);
        assert.ok(result.issues.some(message => issue.test(message)), JSON.stringify(result));
    };
    const inferred = verify([connected, command, chunk, response]);
    assert.equal(inferred.complete, true);
    assert.equal(inferred.commandConnection, 1);
    assert.equal(inferred.commandConnectionSource, 'inferred_timeline');
    const recorded = verify([connected, { ...command, connection: 1 }, chunk, response]);
    assert.equal(recorded.complete, true);
    assert.equal(recorded.commandConnectionSource, 'recorded');
    reject([connected, chunk, response], /Expected one audio-start command, found 0/);
    reject([connected, command, command, chunk, response], /Expected one audio-start command, found 2/);
    reject([connected, { ...command, command: { ...command.command, op: 'status' } }, chunk, response], /not audio-start/);
    reject([connected, command, { event: 'disconnected', connection: 1 }, { event: 'connected', connection: 2 },
        { ...chunk, connection: 2 }, { ...response, connection: 2 }], /Audio arrived on a different connection than the start command/);
    reject([connected, { event: 'disconnected', connection: 1 }, command, chunk, response], /no known TCP connection/);
    reject([connected, { ...command, connection: 2 }, chunk, response], /disagrees with connection timeline/);
    reject([connected, chunk, command, response], /Audio arrived before the start command/);
    reject([connected, command, chunk, { ...response, connection: 2 }], /Completion arrived on a different connection than the start command/);
    // A delayed close from an old socket must not erase the new active connection.
    assert.equal(verify([connected, { event: 'connected', connection: 2 }, { event: 'disconnected', connection: 1 },
        command, { ...chunk, connection: 2 }, { ...response, connection: 2 }]).complete, true);
    console.log(JSON.stringify({ selfTest: 'passed', checks: ['mixture amplitudes', 'mixture RMS', 'edge transient exclusion',
        '440-only', '880-only', 'silence', 'incomplete sample rejection', 'short capture rejection',
        '660-only amplitude and isolation', '660-only RMS', 'custom neighboring diagnostic bins',
        'empty and nonfinite tones rejection', 'nonpositive diagnostic bin rejection', 'tone Nyquist rejection',
        'custom diagnostic Nyquist rejection', 'default diagnostic Nyquist rejection',
        'inferred command connection', 'recorded command connection', 'missing command rejection',
        'duplicate command rejection', 'wrong operation rejection', 'reconnected audio rejection',
        'disconnected command rejection', 'conflicting connection rejection', 'pre-command audio rejection',
        'wrong completion connection rejection', 'late old socket close'] }, null, 2));
}

function main(argv) {
    if (argv.includes('--self-test')) { selfTest(); return; }
    if (!argv.length || argv.includes('--help')) {
        console.log('Usage: node Analyze-Audio.mjs <audio-ID.pcm> [...] [--reference mix.pcm] [--events host-events.jsonl] [--sample-rate 48000] [--window 1] [--trim 0.5] [--start seconds]\nDefaults: PCM16LE mono, middle 1 second, exclude first/last 0.5 seconds. Output is JSON to stdout.\nUse --self-test for deterministic synthetic-signal checks.');
        return;
    }
    const files = [];
    const options = {};
    let reference;
    let events;
    const numeric = { '--sample-rate': 'sampleRate', '--window': 'windowSeconds', '--trim': 'trimSeconds', '--start': 'startSeconds' };
    for (let i = 0; i < argv.length; i++) {
        const arg = argv[i];
        if (arg in numeric) {
            const value = Number(argv[++i]);
            if (!Number.isFinite(value)) throw Error(`Invalid ${arg}`);
            options[numeric[arg]] = value;
        } else if (arg === '--reference' || arg === '--events') {
            const value = argv[++i];
            if (!value || value.startsWith('--')) throw Error(`Missing ${arg} path`);
            if (arg === '--reference') reference = path.resolve(value);
            else events = path.resolve(value);
        } else if (arg.startsWith('--')) throw Error(`Unknown option: ${arg}`);
        else files.push(path.resolve(arg));
    }
    if (!files.length) throw Error('At least one PCM file is required');
    const analyze = file => ({ file, ...analyzePcm(fs.readFileSync(file), options),
        transport: transportEvidence(file, options.sampleRate ?? 48000, events) });
    const referenceAnalysis = reference ? analyze(reference) : undefined;
    const results = files.map(file => {
        const result = analyze(file);
        if (referenceAnalysis) result.relativeToReferenceDb = result.tones.map((tone, i) => ({
            frequencyHz: tone.frequencyHz,
            deltaDb: tone.dbfs === null || referenceAnalysis.tones[i].dbfs === null
                ? null : rounded(tone.dbfs - referenceAnalysis.tones[i].dbfs),
        }));
        return result;
    });
    console.log(JSON.stringify({ method: 'Hann-weighted DFT at 440/880 Hz; report measurements, no automatic device capability verdict',
        notes: ['null dB means zero amplitude / undefined ratio', 'offToneBins are four diagnostic bins, not integrated noise power',
            '880 Hz is a harmonic of 440 Hz: require each isolated source plus mixed reference',
            'Compare consistent volume, capture UID/usage/policy, source playback state, and steady intervals',
            'Transport completeness is required before treating a filtered/silent capture as evidence'],
        reference: referenceAnalysis, results }, null, 2));
}

if (process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
    try { main(process.argv.slice(2)); }
    catch (error) { console.error(String(error)); process.exitCode = 1; }
}

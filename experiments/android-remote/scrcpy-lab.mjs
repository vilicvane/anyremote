// Experimental scrcpy 5.0.1 protocol client. Only the named research AVD is accepted.
// All captures and command logs go to the ignored evidence directory.
import { spawn, execFileSync } from 'node:child_process';
import { createServer } from 'node:http';
import { createConnection } from 'node:net';
import { mkdirSync, appendFileSync, writeFileSync, createWriteStream } from 'node:fs';
import path from 'node:path';
import { setTimeout as delay } from 'node:timers/promises';
import { randomInt } from 'node:crypto';

const root = process.cwd();
const adbPath = path.join(process.env.LOCALAPPDATA, 'Android/Sdk/platform-tools/adb.exe');
const serial = 'emulator-5580';
const artifactRoot = path.join(root, 'artifacts/android-remote-20261013');
const output = path.join(artifactRoot, 'runs', new Date().toISOString().replaceAll(':', '-'));
mkdirSync(output, { recursive: true });
const adb = (...args) => execFileSync(adbPath, ['-s', serial, ...args], { encoding: 'utf8', windowsHide: true }).trim();
if (adb('emu', 'avd', 'name').split('\n')[0].trim() !== 'AnyRemote_Android16_AOSP') throw Error('Wrong AVD');
if (!adb('shell', 'id').includes('uid=2000(shell)')) throw Error('Main experiments require non-root adbd');
const serverPath = '/data/local/tmp/anyremote-scrcpy-v5.0.1.jar';
adb('push', path.join(artifactRoot, 'tools/scrcpy-win64-v5.0.1/scrcpy-server'), serverPath);
const streams = new Map();
function log(event) {
    appendFileSync(path.join(output, 'events.jsonl'), JSON.stringify({ time: new Date().toISOString(), ...event }) + '\n');
}

// A byte reader handles arbitrary TCP packet boundaries. A 15-second deadline
// distinguishes a failed connection/encoder from a merely static display.
class Reader {
    data = Buffer.alloc(0);
    wake;
    error;
    constructor(socket) {
        socket.on('data', data => { this.data = Buffer.concat([this.data, data]); this.wake?.(); });
        socket.on('error', error => { this.error = error; this.wake?.(); });
        socket.on('close', () => { this.error ??= Error('Socket closed'); this.wake?.(); });
    }
    async read(length, timeout = 15000) {
        while (this.data.length < length) {
            if (this.error) throw this.error;
            await new Promise((resolve, reject) => {
                const timer = timeout ? setTimeout(() => reject(Error('Read deadline')), timeout) : undefined;
                this.wake = () => { clearTimeout(timer); resolve(); };
            });
        }
        const result = this.data.subarray(0, length);
        this.data = this.data.subarray(length);
        return result;
    }
}

async function connect(port) {
    return new Promise((resolve, reject) => {
        const socket = createConnection({ host: '127.0.0.1', port });
        socket.once('error', reject);
        socket.once('connect', () => { socket.removeListener('error', reject); resolve(socket); });
    });
}

async function start({ name, display = '900x700/160', destroy = false, main = false }) {
    if (!/^[a-z0-9-]+$/.test(name)) throw Error('Use a simple stream name');
    if (streams.has(name)) throw Error('Stream already exists');
    const scid = randomInt(0x10000000, 0x7fffffff).toString(16);
    const port = Number(adb('forward', 'tcp:0', `localabstract:scrcpy_${scid}`));
    const args = ['5.0.1', `scid=${scid}`, 'tunnel_forward=true', 'audio=false', 'control=true',
        'video_codec=h264', 'video_bit_rate=2000000', 'max_fps=15', 'clipboard_autosync=false',
        'power_on=false', 'cleanup=false', ...(main ? ['display_id=0'] :
            [`new_display=${display}`, 'flex_display=true', `vd_destroy_content=${destroy}`, 'vd_system_decorations=false'])];
    const child = spawn(adbPath, ['-s', serial, 'shell', `CLASSPATH=${serverPath}`, 'app_process', '/',
        'com.genymobile.scrcpy.Server', ...args], { windowsHide: true });
    const stream = { name, port, scid, child, packets: 0, bytes: 0, sessions: [], closed: false, serverLog: '' };
    streams.set(name, stream);
    for (const source of [child.stdout, child.stderr]) source.on('data', data => {
        appendFileSync(path.join(output, `${name}-server.log`), data);
        stream.serverLog += data.toString();
        const match = stream.serverLog.match(/New display: .*\(id=(\d+)\)/);
        if (match) stream.displayId = Number(match[1]);
    });
    child.on('exit', (code, signal) => { stream.exit = { code, signal }; });
    child.on('error', error => { stream.exit = { error: String(error) }; });
    log({ event: 'start', name, args });
    try {
        // adb forward accepts TCP before the guest abstract socket exists. Retry only
        // that startup handshake; after dummy-byte success the connection is committed.
        for (let attempt = 0; attempt < 50; attempt++) {
            let socket;
            try {
                socket = await connect(port);
                const reader = new Reader(socket);
                const dummy = await reader.read(1, 1000);
                if (dummy[0] !== 0) throw Error('Bad dummy byte');
                stream.video = socket;
                stream.reader = reader;
                break;
            } catch (error) {
                socket?.destroy();
                if (attempt === 49 || stream.exit) throw error;
                await delay(100);
            }
        }
        stream.control = await connect(port);
        stream.control.on('data', data => appendFileSync(path.join(output, `${name}-control.bin`), data));
        stream.control.on('error', error => log({ event: 'controlError', name, error: String(error) }));
        stream.deviceName = (await stream.reader.read(64)).toString().replace(/\0.*$/, '');
        stream.codec = (await stream.reader.read(4)).toString();
        stream.capture = capture(stream).catch(error => {
            stream.captureError = String(error);
            log({ event: 'captureEnded', name, error: String(error) });
        });
        const deadline = Date.now() + 15000;
        while (!stream.width && !stream.captureError && Date.now() < deadline) await delay(50);
        if (!stream.width) throw Error(stream.captureError || 'No video session');
        return state(stream);
    } catch (error) {
        stream.startError = String(error);
        log({ event: 'startFailed', name, error: String(error) });
        await stop(stream);
        streams.delete(name);
        throw error;
    }
}

async function capture(stream) {
    while (!stream.stopping) {
        const header = await stream.reader.read(12, 0);
        if (header[0] & 0x80) {
            stream.width = header.readUInt32BE(4);
            stream.height = header.readUInt32BE(8);
            stream.file?.end();
            const session = { width: stream.width, height: stream.height, flags: header.readUInt32BE(0),
                packets: 0, bytes: 0, configWritten: false, keyframeWritten: false,
                file: `${stream.name}-${stream.sessions.length}.h264` };
            stream.sessions.push(session);
            stream.file = createWriteStream(path.join(output, session.file));
            log({ event: 'session', name: stream.name, ...session });
        } else {
            const flags = header.readBigUInt64BE(0);
            const size = header.readUInt32BE(8);
            if (size > 32 * 1024 * 1024) throw Error('Unreasonable frame length');
            const payload = await stream.reader.read(size, 0);
            await new Promise((resolve, reject) => stream.file.write(payload, error => error ? reject(error) : resolve()));
            stream.packets++;
            stream.bytes += size;
            const session = stream.sessions.at(-1);
            session.packets++;
            session.bytes += size;
            session.configWritten ||= Boolean(flags & (1n << 62n));
            session.keyframeWritten ||= Boolean(flags & (1n << 61n));
            stream.lastFrame = { time: new Date().toISOString(), pts: String(flags & ((1n << 61n) - 1n)),
                config: Boolean(flags & (1n << 62n)), keyframe: Boolean(flags & (1n << 61n)) };
        }
    }
}

function state(stream) {
    const { name, port, scid, displayId, width, height, deviceName, codec, packets, bytes, sessions, lastFrame,
        closed, captureError, startError, exit } = stream;
    return { name, port, scid, displayId, width, height, deviceName, codec, packets, bytes, sessions, lastFrame,
        closed, captureError, startError, exit };
}

function send(stream, command) {
    let packet;
    if (command.op === 'app') {
        const value = Buffer.from(command.package);
        packet = Buffer.concat([Buffer.from([16, value.length]), value]);
    } else if (command.op === 'resize') {
        packet = Buffer.alloc(5); packet[0] = 21;
        packet.writeUInt16BE(command.width, 1); packet.writeUInt16BE(command.height, 3);
    } else if (command.op === 'key') {
        packet = Buffer.alloc(14); packet[0] = 0; packet[1] = command.action;
        packet.writeUInt32BE(command.keycode, 2); packet.writeUInt32BE(command.repeat || 0, 6);
        packet.writeUInt32BE(command.meta || 0, 10);
    } else if (command.op === 'text') {
        const value = Buffer.from(command.text);
        packet = Buffer.alloc(5); packet[0] = 1; packet.writeUInt32BE(value.length, 1);
        packet = Buffer.concat([packet, value]);
    } else if (command.op === 'touch') {
        packet = Buffer.alloc(32); packet[0] = 2; packet[1] = command.action;
        packet.writeBigUInt64BE(BigInt(command.pointer || 0), 2);
        packet.writeInt32BE(command.x, 10); packet.writeInt32BE(command.y, 14);
        packet.writeUInt16BE(stream.width, 18); packet.writeUInt16BE(stream.height, 20);
        packet.writeUInt16BE(command.action === 1 ? 0 : 65535, 22);
    } else if (command.op === 'reset') packet = Buffer.from([17]);
    else throw Error('Unknown input operation');
    stream.control.write(packet);
}

async function stop(stream) {
    if (stream.closed) return state(stream);
    stream.stopping = true;
    stream.control?.destroy();
    stream.video?.destroy();
    await stream.capture;
    if (stream.file) await new Promise(resolve => stream.file.end(resolve));
    if (!stream.forwardRemoved) {
        adb('forward', '--remove', `tcp:${stream.port}`);
        stream.forwardRemoved = true;
    }
    const guestPids = () => adb('shell', 'ps', '-A', '-o', 'PID,ARGS').split('\n').flatMap(line => {
        const match = line.trim().match(/^(\d+) app_process \/ com\.genymobile\.scrcpy\.Server 5\.0\.1 (.*)$/);
        return match && match[2].split(' ').includes(`scid=${stream.scid}`) ? [Number(match[1])] : [];
    });
    const deadline = Date.now() + 5000;
    while (!stream.exit && Date.now() < deadline) await delay(50);
    // An unconnected server may still be blocked in accept(). Terminate only the
    // exact app_process carrying this client's random session ID, then verify it.
    const remaining = guestPids();
    for (const pid of remaining) {
        log({ event: 'terminateOwnedServer', name: stream.name, pid, scid: stream.scid });
        adb('shell', 'kill', '-TERM', String(pid));
    }
    const cleanupDeadline = Date.now() + 3000;
    while ((guestPids().length || !stream.exit) && Date.now() < cleanupDeadline) await delay(100);
    if (guestPids().length || !stream.exit) throw Error(`Server did not exit: ${stream.name}; retry stop after inspection`);
    stream.closed = true;
    return state(stream);
}

async function command(value) {
    log({ event: 'command', ...value });
    if (value.op === 'start') return start(value);
    if (value.op === 'status') return { output, streams: [...streams.values()].map(state) };
    if (value.op === 'stop') return stop(streams.get(value.name));
    if (value.op === 'finish') {
        for (const stream of streams.values()) if (!stream.closed) await stop(stream);
        writeFileSync(path.join(output, 'final.json'), JSON.stringify([...streams.values()].map(state), null, 2));
        adb('shell', 'rm', serverPath);
        server.close();
        return { output };
    }
    const stream = streams.get(value.name);
    if (!stream || stream.closed) throw Error('No live stream');
    if (value.op === 'tap') {
        send(stream, { ...value, op: 'touch', action: 0 });
        send(stream, { ...value, op: 'touch', action: 1 });
    } else if (value.op === 'press') {
        send(stream, { ...value, op: 'key', action: 0 });
        send(stream, { ...value, op: 'key', action: 1 });
    } else send(stream, value);
    return state(stream);
}

// This temporary loopback-only endpoint makes individual experiments inspectable.
// Requests are serialized; it is not a network service or a product protocol.
let pending = Promise.resolve();
const server = createServer(async (request, response) => {
    try {
        if (request.method !== 'POST' || request.url !== '/command') throw Error('POST /command required');
        let body = '';
        for await (const part of request) { body += part; if (body.length > 65536) throw Error('Request too large'); }
        const result = pending.then(() => command(JSON.parse(body)));
        pending = result.catch(() => {});
        response.setHeader('Content-Type', 'application/json');
        response.end(JSON.stringify(await result));
    } catch (error) { response.statusCode = 500; response.end(JSON.stringify({ error: String(error) })); }
});
server.listen(28190, '127.0.0.1', () => console.log(JSON.stringify({ output, serial, port: 28190 })));

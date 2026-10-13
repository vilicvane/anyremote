// Ordinary APK experiments: guest TCP -> emulator gateway -> host loopback.
// No adb forward/reverse is used by this server. This is a local lab protocol.
import net from 'node:net';
import http from 'node:http';
import path from 'node:path';
import fs from 'node:fs';
import { createHash } from 'node:crypto';

const output = path.resolve('artifacts/android-remote-20261013/ordinary-runs', new Date().toISOString().replaceAll(':', '-'));
fs.mkdirSync(output, { recursive: true });
const pending = new Map();
const events = [];
let peer;
let hello;
let sequence = 0;
let connectionSequence = 0;
let mediaSequence = 0;

function record(value) {
    const event = { hostTime: new Date().toISOString(), ...value };
    fs.appendFileSync(path.join(output, 'host-events.jsonl'), JSON.stringify(event) + '\n');
    events.push(event);
    if (events.length > 80) events.shift();
    return event;
}

function savePayload(message) {
    // Persist media separately, keeping protocol logs and command responses small.
    for (const key of ['imageBase64', 'pcmBase64', 'data']) {
        if (typeof message[key] !== 'string') continue;
        const audio = key === 'pcmBase64' || message.type === 'audio';
        const ext = audio ? 'pcm' : message.mime === 'image/jpeg' || message.format === 'jpeg' ? 'jpg' : 'png';
        const bytes = Buffer.from(message[key], 'base64');
        const name = `${String(++mediaSequence).padStart(5, '0')}-${String(message.id || 'event').replace(/[^a-zA-Z0-9-]/g, '_')}.${ext}`;
        fs.writeFileSync(path.join(output, name), bytes);
        delete message[key];
        message.mediaFile = name;
        message.mediaBytes = bytes.length;
        message.sha256 = createHash('sha256').update(bytes).digest('hex');
        if (audio) fs.appendFileSync(path.join(output, `audio-${message.id}.pcm`), bytes);
    }
    if (message.result && typeof message.result === 'object') savePayload(message.result);
    return message;
}

const tcp = net.createServer(socket => {
    if (peer && !peer.destroyed) { socket.end(); return; }
    peer = socket;
    hello = undefined;
    const connection = ++connectionSequence;
    record({ event: 'connected', connection, address: socket.remoteAddress });
    let buffered = '';
    socket.setEncoding('utf8');
    socket.on('data', chunk => {
        buffered += chunk;
        if (buffered.length > 16 * 1024 * 1024) { socket.destroy(Error('Message exceeds lab limit')); return; }
        let end;
        while ((end = buffered.indexOf('\n')) >= 0) {
            const line = buffered.slice(0, end);
            buffered = buffered.slice(end + 1);
            if (!line) continue;
            try {
                const message = savePayload(JSON.parse(line));
                if (message.type === 'hello') hello = message;
                record({ event: 'received', connection, message });
                if (message.type === 'response' || message.type === 'frame') {
                    const request = pending.get(String(message.id));
                    if (request && request.socket === socket) { clearTimeout(request.timer); pending.delete(String(message.id)); request.resolve(message); }
                }
            } catch (error) { record({ event: 'parseError', error: String(error) }); socket.destroy(); }
        }
    });
    socket.on('error', error => record({ event: 'socketError', connection, error: String(error) }));
    socket.on('close', () => {
        record({ event: 'disconnected', connection });
        for (const [id, request] of pending) {
            if (request.socket !== socket) continue;
            clearTimeout(request.timer); request.reject(Error('Android connection closed')); pending.delete(id);
        }
        if (peer === socket) peer = undefined;
    });
});

const api = http.createServer(async (request, response) => {
    response.setHeader('Content-Type', 'application/json');
    try {
        if (request.method === 'GET' && request.url === '/status') {
            response.end(JSON.stringify({ output, connected: Boolean(peer && !peer.destroyed), hello, events: events.slice(-12) }));
            return;
        }
        if (request.method !== 'POST' || request.url !== '/command') throw Error('Use POST /command or GET /status');
        let body = '';
        for await (const chunk of request) { body += chunk; if (body.length > 65536) throw Error('Command too large'); }
        const command = JSON.parse(body);
        if (command.op === 'host-close-peer') {
            peer?.destroy(); response.end(JSON.stringify({ disconnected: true })); return;
        }
        if (command.op === 'host-finish') {
            if (pending.size) throw Error('Commands are still pending');
            peer?.end(); tcp.close(); api.close(); response.end(JSON.stringify({ output })); return;
        }
        if (!peer || peer.destroyed) throw Error('No Android connection');
        if (pending.size >= 8) throw Error('Too many pending lab commands');
        command.id = String(++sequence);
        record({ event: 'command', connection: connectionSequence, command });
        const result = new Promise((resolve, reject) => {
            const timer = setTimeout(() => { pending.delete(command.id); reject(Error('Command deadline exceeded')); }, 45000);
            pending.set(command.id, { resolve, reject, timer, socket: peer });
        });
        peer.write(JSON.stringify(command) + '\n');
        response.end(JSON.stringify(await result));
    } catch (error) { response.statusCode = 500; response.end(JSON.stringify({ error: String(error) })); }
});

tcp.listen(28200, '127.0.0.1');
api.listen(28201, '127.0.0.1', () => console.log(JSON.stringify({ output, guestDestination: '10.0.2.2:28200', api: '127.0.0.1:28201' })));

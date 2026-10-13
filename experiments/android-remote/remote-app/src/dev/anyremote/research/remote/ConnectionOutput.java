package dev.anyremote.research.remote;

import java.util.UUID;
import java.util.concurrent.ArrayBlockingQueue;

/** One socket's bounded output. A retired socket can never accept a later callback. */
final class ConnectionOutput {
    final String id = UUID.randomUUID().toString();
    private final ArrayBlockingQueue<String> queue = new ArrayBlockingQueue<>(48);
    private final Runnable closeSocket;
    private boolean active = true;

    ConnectionOutput(Runnable closeSocket) { this.closeSocket = closeSocket; }

    synchronized boolean isActive() { return active; }

    synchronized boolean send(String message) {
        if (!active) return false;
        if (queue.offer(message)) return true;
        close();
        return false;
    }

    String take() throws InterruptedException { return queue.take(); }

    synchronized void close() {
        if (!active) return;
        active = false;
        queue.clear();
        closeSocket.run();
    }
}

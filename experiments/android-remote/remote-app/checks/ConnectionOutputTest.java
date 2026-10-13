package dev.anyremote.research.remote;

import java.util.concurrent.CountDownLatch;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.concurrent.atomic.AtomicReference;

/** Host-JVM checks of the actual socket-output boundary; no emulator or Android stubs. */
public final class ConnectionOutputTest {
    public static void main(String[] args) throws Exception {
        AtomicInteger oldClosed = new AtomicInteger();
        AtomicInteger newClosed = new AtomicInteger();
        ConnectionOutput oldOutput = new ConnectionOutput(oldClosed::incrementAndGet);
        ConnectionOutput newOutput = new ConnectionOutput(newClosed::incrementAndGet);
        require(!oldOutput.id.equals(newOutput.id), "reconnect must have a distinct identity");

        // Model a response/chunk/callback suspended while the host reconnects and reuses id=1.
        CountDownLatch release = new CountDownLatch(1);
        AtomicReference<Throwable> failure = new AtomicReference<>();
        Thread lateReply = new Thread(() -> {
            try {
                release.await();
                for (String type : new String[] {"response", "frame", "audio", "gestureCompleted"}) {
                    require(!oldOutput.send(type + ":id=1"), "retired origin accepted " + type);
                }
            } catch (Throwable error) { failure.set(error); }
        });
        lateReply.start();
        require(oldOutput.send("stale queued chunk"), "initial send");
        oldOutput.close();
        require(newOutput.send("new response:id=1"), "replacement must accept its own response");
        release.countDown();
        lateReply.join(2000);
        require(!lateReply.isAlive(), "callback did not complete");
        if (failure.get() != null) throw new AssertionError(failure.get());
        require(newOutput.take().equals("new response:id=1"), "old callback contaminated replacement");
        require(oldClosed.get() == 1 && newClosed.get() == 0, "old close must not close replacement");

        // A producer overflowing an old socket can only close that same socket.
        AtomicInteger overflowClosed = new AtomicInteger();
        ConnectionOutput overflowing = new ConnectionOutput(overflowClosed::incrementAndGet);
        for (int i = 0; i < 48; i++) require(overflowing.send("chunk:" + i), "queue capacity");
        require(!overflowing.send("overflow"), "overflow must be explicit failure");
        require(!overflowing.isActive() && overflowClosed.get() == 1, "overflow must retire own socket");
        overflowing.close();
        require(overflowClosed.get() == 1, "close must be idempotent");
        require(!overflowing.send("late response"), "overflowed origin must stay retired");
        require(newOutput.send("still live"), "replacement changed after old overflow");
        require(newOutput.take().equals("still live"), "replacement queue changed");

        // Serialize close against in-flight producer work; no sends after close returns survive.
        AtomicInteger raceClosed = new AtomicInteger();
        ConnectionOutput racing = new ConnectionOutput(raceClosed::incrementAndGet);
        Thread producer = new Thread(() -> {
            for (int i = 0; i < 1000; i++) racing.send("racing:" + i);
        });
        producer.start();
        racing.close();
        producer.join(2000);
        require(!producer.isAlive() && !racing.send("after close"), "close/producer boundary");
        require(raceClosed.get() == 1, "concurrent retirement closed more than once");
        newOutput.close();
        System.out.println("PASS: old async output, reused request id, overflow, and concurrent retirement stay socket-bound");
    }

    private static void require(boolean condition, String message) {
        if (!condition) throw new AssertionError(message);
    }
}

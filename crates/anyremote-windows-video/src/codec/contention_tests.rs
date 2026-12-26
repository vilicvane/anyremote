//! Only the exact child test changes its own CPU affinity. No capture or windows.
use super::*;
use std::{
    io::Read,
    process::{Command, Stdio},
    sync::Barrier,
    thread::{self, JoinHandle},
};
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetProcessAffinityMask, SetProcessAffinityMask,
};

#[test]
fn concurrent_fresh_and_predictive_decoders_keep_each_access_unit() {
    const CHILD: &str = "ANYREMOTE_VIDEO_CONTENTION_TEST_CHILD";
    let name = concat!(
        module_path!(),
        "::concurrent_fresh_and_predictive_decoders_keep_each_access_unit"
    );
    let name = name.split_once("::").unwrap().1;
    if std::env::var(CHILD).as_deref() == Ok(name) {
        pressured_decoders();
        return;
    }
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture", "--test-threads=1"])
        .env(CHILD, name)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let stdout = read_child_output(child.stdout.take().unwrap());
    let stderr = read_child_output(child.stderr.take().unwrap());
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut timed_out = false;
    while child.try_wait().unwrap().is_none() {
        if Instant::now() >= deadline {
            child.kill().unwrap();
            timed_out = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let status = child.wait().unwrap();
    let stdout = stdout.join().unwrap();
    let stderr = stderr.join().unwrap();
    let stdout = String::from_utf8_lossy(&stdout);
    let stderr = String::from_utf8_lossy(&stderr);
    assert!(
        !timed_out,
        "owned codec test child exceeded deadline: {stdout}\n{stderr}"
    );
    assert!(status.success(), "{stdout}\n{stderr}");
    assert!(
        stdout.contains("test result: ok. 1 passed;"),
        "exact child did not run: {stdout}"
    );
}

fn read_child_output(mut stream: impl Read + Send + 'static) -> JoinHandle<Vec<u8>> {
    thread::spawn(move || {
        let mut bytes = Vec::new();
        stream.read_to_end(&mut bytes).unwrap();
        bytes
    })
}

fn pressured_decoders() {
    let (mut process, mut system) = (0usize, 0usize);
    // SAFETY: This isolated test process owns its affinity. Parent and unrelated
    // test processes keep their original masks; no target process is accessed.
    unsafe {
        GetProcessAffinityMask(GetCurrentProcess(), &mut process, &mut system).unwrap();
    }
    let mask = (0..usize::BITS)
        .filter(|bit| process & (1usize << bit) != 0)
        .take(2)
        .fold(0, |mask, bit| mask | (1usize << bit));
    assert_ne!(mask, 0);
    // SAFETY: The mask is a nonempty subset of this process's permitted CPUs.
    unsafe {
        SetProcessAffinityMask(GetCurrentProcess(), mask).unwrap();
    }
    let cancellation = Cancellation::new().unwrap();
    let mut encoder = Encoder::new(config(), Selection::Software, None).unwrap();
    let mut reference = decoder([64, 64]);
    let mut frames = Vec::new();
    for index in 0..8 {
        let mut pixels = vec![if index % 2 == 0 { 16 } else { 235 }; 64 * 64];
        pixels.resize(64 * 64 * 3 / 2, 128);
        let time = index * 166_667;
        let (packet, _) = encoder
            .encode_nv12(&pixels, time, 166_667, index == 4, &wait(&cancellation))
            .unwrap();
        let pixels = reference
            .decode_nv12(&packet, time, 166_667, &wait(&cancellation))
            .unwrap();
        frames.push((packet, time, pixels));
    }
    assert!(
        frames
            .iter()
            .any(|(packet, _, _)| nal_types(packet).contains(&1)),
        "requires real predicted frames"
    );
    drop((encoder, reference));
    let start = Barrier::new(4);
    thread::scope(|scope| {
        for worker in 0..4 {
            let frames = &frames;
            let start = &start;
            scope.spawn(move || {
                start.wait();
                let cancellation = Cancellation::new().unwrap();
                for round in 0..8 {
                    let mut continued = decoder([64, 64]);
                    for (index, (packet, time, expected)) in frames.iter().enumerate() {
                        if index == 4 {
                            continued = decoder([64, 64]);
                        }
                        let actual = continued
                            .decode_nv12(packet, *time, 166_667, &wait(&cancellation))
                            .unwrap_or_else(|error| {
                                panic!(
                                    "worker={worker} round={round} frame={index} time={time} \
                                     bytes={} nals={:?}: {error:#}; {}",
                                    packet.len(),
                                    nal_types(packet),
                                    synthetic_replay(packet),
                                )
                            });
                        assert!(
                            &actual == expected,
                            "pixels: worker={worker} round={round} frame={index}"
                        );
                    }
                }
            });
        }
    });
}

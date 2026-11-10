"""Measure how far rkbx_link's beat triggers are from the audible beat.

Records audio (the output device via loopback, or a microphone) while
listening for rkbx_link's OSC beat triggers, finds the kick drums, and works
out the shift that best lines the triggers up with them. Then suggests a
`keeper.delay_compensation` that would remove it.

    pip install soundcard numpy
    python calibrate_latency.py --list
    python calibrate_latency.py --device "Hercules" --seconds 30
    python calibrate_latency.py --device "USB2.0 Microphone" --mic   # includes the speakers

Play a track with a clear kick on every beat. Stop anything else listening on
the OSC port first (DJ2LED), or set rkbx_link to send somewhere else and pass
--port.

Loopback measures up to the sound card. A microphone in front of the speakers
also includes the speakers and the air (about 3 ms per metre), which is what
the audience hears. Neither includes the lights' own delay (serial, LED
controller); add that on top if you know it.

--selftest checks the analysis on synthetic audio with a known shift.
"""
import argparse
import socket
import sys
import threading
import time

import numpy as np

FS = 48000
ENV_RATE = 2000  # onset envelope samples per second (0.5 ms)
MAX_SHIFT = 0.2  # seconds either way


def onset_strength(audio, fs):
    """Onsets: rise of the full-band amplitude envelope (2 ms window), at ENV_RATE.

    Tried on synthetic kicks (plain 55 Hz sine, pitch drop with a click, slow
    5 ms attack): within 1 ms of the true start. A low-passed energy envelope
    was 7-12 ms late, since a 50 Hz wave takes a while to build up energy.
    """
    w = max(1, int(0.002 * fs))
    env = np.convolve(np.abs(audio), np.ones(w) / w, mode="same")
    hop = fs // ENV_RATE
    n = len(env) // hop
    env = env[: n * hop].reshape(n, hop).mean(axis=1)
    env = np.log1p(env * 100)
    rise = np.diff(env, prepend=env[0])
    return np.maximum(rise, 0)


def best_shift(onsets, audio_t0, triggers):
    """Shift s (seconds) maximising onset strength at trigger + s.

    Positive s: the audible kick comes s after the trigger.
    Returns (s, score per candidate, candidates, sharpness).
    """
    shifts = np.arange(-MAX_SHIFT, MAX_SHIFT, 1 / ENV_RATE)
    trig = np.asarray(triggers) - audio_t0
    scores = np.zeros(len(shifts))
    # Sum a slightly widened onset (+-1 sample) so 0.5 ms grid jitter doesn't matter
    widened = np.convolve(onsets, [0.5, 1, 0.5], mode="same")
    for i, s in enumerate(shifts):
        idx = np.round((trig + s) * ENV_RATE).astype(int)
        idx = idx[(idx >= 0) & (idx < len(widened))]
        scores[i] = widened[idx].mean() if len(idx) else 0
    i = int(np.argmax(scores))
    # How much the peak stands out from the rest
    rest = np.delete(scores, range(max(0, i - 20), i + 21))
    sharpness = (scores[i] - rest.mean()) / (rest.std() + 1e-12)
    return shifts[i], scores, shifts, sharpness


def record(device_name, mic, seconds, port, address):
    import soundcard as sc

    devices = sc.all_microphones(include_loopback=not mic)
    devices = [d for d in devices if d.isloopback != mic and device_name.lower() in d.name.lower()]
    if not devices:
        sys.exit(f"No {'microphone' if mic else 'loopback'} device matching {device_name!r}; try --list")
    dev = devices[0]
    print(f"Recording {dev.name} ({'mic' if mic else 'loopback'}) for {seconds:.0f} s")

    triggers = []
    stop = threading.Event()

    def listen():
        s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        s.bind(("127.0.0.1", port))
        s.settimeout(0.2)
        while not stop.is_set():
            try:
                p, _ = s.recvfrom(4096)
            except socket.timeout:
                continue
            t = time.perf_counter()
            if p.split(b"\0", 1)[0] == address:
                triggers.append(t)
        s.close()

    th = threading.Thread(target=listen, daemon=True)
    th.start()

    block = 480  # 10 ms
    chunks, stamps = [], []
    frames = 0
    with dev.recorder(samplerate=FS, channels=1, blocksize=block) as r:
        r.record(numframes=FS // 2)  # let the stream settle
        end = time.perf_counter() + seconds
        while time.perf_counter() < end:
            d = r.record(numframes=block)
            stamps.append((frames + len(d), time.perf_counter()))
            chunks.append(d[:, 0])
            frames += len(d)
    stop.set()
    th.join()

    audio = np.concatenate(chunks)
    # Time of the first sample: a block returns at or after its last sample was
    # captured, so the earliest (return time - samples so far / FS) is closest.
    t0 = min(t - n / FS for n, t in stamps)
    return audio, t0, triggers


def analyse(audio, t0, triggers, fs=FS):
    if len(triggers) < 8:
        sys.exit(f"Only {len(triggers)} triggers; is rkbx_link sending to this port?")
    level = float(np.sqrt(np.mean(audio**2)))
    if level < 1e-4:
        sys.exit("The recording is silent; wrong device, or the deck is muted?")
    onsets = onset_strength(audio, fs)
    s, scores, shifts, sharp = best_shift(onsets, t0, triggers)
    return s, sharp, len(triggers), level


def selftest():
    rng = np.random.default_rng(1)
    fs, secs, bpm = FS, 20, 175.0
    for true_shift in (0.0, 0.0123, -0.031, 0.087):
        n = fs * secs
        audio = rng.normal(0, 0.02, n)  # hats/noise
        beats = np.arange(0.5, secs - 0.5, 60 / bpm)
        kick = np.sin(2 * np.pi * 55 * np.arange(int(0.12 * fs)) / fs) * np.exp(-np.arange(int(0.12 * fs)) / (0.04 * fs))
        for b in beats:
            i = int((b + true_shift) * fs)
            if 0 <= i < n - len(kick):
                audio[i : i + len(kick)] += 0.8 * kick
        t0 = 1000.0
        triggers = t0 + beats + rng.normal(0, 0.0007, len(beats))  # 0.7 ms trigger jitter
        s, sharp, _, _ = analyse(audio, t0, triggers, fs)
        ok = abs(s - true_shift) < 0.002
        print(f"true {true_shift*1000:+6.1f} ms  found {s*1000:+6.1f} ms  sharpness {sharp:5.1f}  {'ok' if ok else 'FAIL'}")
        assert ok


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--list", action="store_true", help="list devices")
    ap.add_argument("--device", default="", help="part of the device name")
    ap.add_argument("--mic", action="store_true", help="record a microphone instead of a loopback")
    ap.add_argument("--seconds", type=float, default=30)
    ap.add_argument("--port", type=int, default=4460, help="OSC port rkbx_link sends to")
    ap.add_argument("--address", default="/master/beat/trigger/1")
    ap.add_argument("--current", type=float, default=None, help="your current keeper.delay_compensation")
    ap.add_argument("--selftest", action="store_true")
    a = ap.parse_args()

    if a.selftest:
        selftest()
        return
    if a.list:
        import soundcard as sc

        for d in sc.all_microphones(include_loopback=True):
            print(("loopback  " if d.isloopback else "mic       ") + d.name)
        return

    audio, t0, triggers = record(a.device, a.mic, a.seconds, a.port, a.address.encode())
    s, sharp, n, level = analyse(audio, t0, triggers)
    print(f"{n} triggers, audio level {level:.3f}")
    print(f"The kick comes {s*1000:+.1f} ms after the trigger (match sharpness {sharp:.1f}; below ~5 is unreliable)")
    # delay_compensation advances the output by that many ms
    change = -s * 1000
    if a.current is not None:
        print(f"Suggested keeper.delay_compensation: {a.current + change:.0f} (now {a.current:.0f})")
    else:
        print(f"Change keeper.delay_compensation by {change:+.0f} ms (pass --current to get the new value)")


if __name__ == "__main__":
    main()

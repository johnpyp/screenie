"""Recording a window records the window itself: not whatever covers it, and not the
screen it was on once you switch away."""

import subprocess

import pytest
from PIL import Image

from harness import wait_for

NO_COUNTDOWN = "recording:\n  countdown: 0\n"
RED, BLUE = "ff0000", "0000ff"


def content(window):
    """A sway window's content rectangle (inside its border), as (x, y, width, height)."""
    outer, inner = window["rect"], window["window_rect"]
    return outer["x"] + inner["x"], outer["y"] + inner["y"], inner["width"], inner["height"]


def resize(session, app_id, width, height):
    """Resize a floating window; foot rounds the size to whole character cells."""
    session.swaymsg(f"[app_id={app_id}] resize set {width} {height}")
    wait_for(
        lambda: abs(session.window(app_id)["rect"]["width"] - width) < 20, f"{app_id} to be resized"
    )


@pytest.fixture
def solid(session, home):
    """Open a floating window of one colour (a `foot` with nothing in it) on HEADLESS-1."""
    opened = []

    def open_window(app_id, color, width=600, height=400):
        session.swaymsg("focus output HEADLESS-1")
        cmd = [
            "foot",
            "-c",
            "/dev/null",
            "--app-id",
            app_id,
            "-o",
            f"colors.background={color}",
            "sleep",
            "600",
        ]
        opened.append(
            subprocess.Popen(cmd, env={**session.env, "HOME": str(home)}, stderr=subprocess.DEVNULL)
        )
        wait_for(lambda: session.window(app_id), f"the {app_id} window")
        place = f"[app_id={app_id}] floating enable, resize set {width} {height}, move position 300 200, focus"

        def placed():
            # Sway briefly reports the requested size before foot has applied
            # its first (tiled) configure. Check on the next poll so we catch
            # that configure undoing the resize before aiming the pointer.
            window = session.window(app_id)
            rect = window["rect"]
            if window["type"] == "floating_con" and about(
                (rect["width"], rect["height"]), (width, height)
            ):
                return content(window)
            session.swaymsg(place)
            return None

        return wait_for(placed, f"{app_id} to settle", interval=0.2)

    yield open_window
    for p in opened:
        p.kill()
        p.wait()


@pytest.fixture
def workspace(session):
    """Switch workspaces during the test, and back after."""
    before = next(w["name"] for w in session.swaymsg("-t", "get_workspaces") if w["focused"])
    yield lambda name: session.swaymsg(f"workspace {name}")
    session.swaymsg(f"workspace {before}")


def frames(video, into):
    """Every frame of `video`, decoded."""
    into.mkdir()
    subprocess.run(
        [
            "ffmpeg",
            "-v",
            "error",
            "-i",
            str(video),
            "-fps_mode",
            "passthrough",
            str(into / "%03d.png"),
        ],
        check=True,
    )
    return [Image.open(p).convert("RGB") for p in sorted(into.glob("*.png"))]


def about(size, expected):
    """Sizes equal but for foot's catching up with a resize (it snaps to whole cells)."""
    return all(abs(a - b) <= 16 for a, b in zip(size, expected, strict=True))


def is_red(pixel):
    r, g, b = pixel
    return r > 180 and g < 80 and b < 80


def assert_red_window(video):
    """Check every frame, including the first and the one at window close."""
    assert video, "no frames"
    for i, frame in enumerate(video):
        width, height = frame.size
        assert is_red(frame.getpixel((width * 3 // 4, height * 3 // 4))), (
            f"frame {i} isn't the window"
        )


def record_window(daemon, input, window, out, *args):
    """`screenie record ARGS`, picking `window` in the selector (switched to window mode
    with its key, unless ARGS start there)."""
    x, y, w, h = window
    daemon.spawn("record", *args, "-o", str(out))
    daemon.wait_log(r"selector keyboard focus .*active=true")
    if "window" not in args:
        input.keys("2")
    input.click(x + w / 2, y + h / 2)
    input.keys("return")
    daemon.wait_status("recording", timeout=10)


def record_and_stop(daemon, input, window, out, during, *args):
    """Record `window`, run `during()`, then stop and wait for the file."""
    mark = daemon.mark()
    record_window(daemon, input, window, out, *args)
    during()
    assert daemon.cli("record").returncode == 0
    daemon.wait_log(r"recording saved", after=mark, timeout=15)
    assert out.exists()


@pytest.mark.config(NO_COUNTDOWN)
def test_a_picked_window_is_recorded_by_itself(session, daemon, input, home, solid, workspace):
    target = solid("target", RED)
    x, y, w, h = target
    out = home / "window.mp4"

    def during():
        solid("cover", BLUE)  # right on top of it
        wait_for(
            lambda: session.screenshot(home / "covered.png").pixel(x + w / 2, y + h / 2)[2] > 180,
            "the cover",
        )
        workspace("9")
        wait_for(lambda: not session.window("cover")["visible"], "the other workspace")
        input.move(1000, 900)

    record_and_stop(daemon, input, target, out, during)
    video = frames(out, home / "frames")
    assert_red_window(video)
    assert about(video[0].size, (w, h))  # the window's size, not the screen's
    daemon.assert_healthy()


@pytest.mark.config(NO_COUNTDOWN)
def test_a_resized_window_is_fitted_into_the_video(session, daemon, input, home, solid):
    target = solid("target", RED)
    _, _, w, h = target
    out = home / "resized.mp4"

    def during():
        resize(session, "target", 1000, 300)
        daemon.wait_log(r"recorded frames changed")

    record_and_stop(daemon, input, target, out, during, "window", "-i")
    video = frames(out, home / "frames")
    first, last = video[0], video[-1]
    width, height = first.size
    assert last.size == first.size and about(first.size, (w, h))
    # Wider now: scaled to the video's width, with bars above and below. (The pointer
    # rests at the centre, where the window was picked.)
    assert is_red(last.getpixel((width // 4, height // 2)))
    assert max(last.getpixel((width // 2, 20))) < 40


@pytest.mark.config(NO_COUNTDOWN)
def test_closing_the_recorded_window_saves_the_recording(session, daemon, input, home, solid):
    target = solid("target", RED)
    out = home / "closed.mp4"
    mark = daemon.mark()
    record_window(daemon, input, target, out, "window", "-i")
    session.swaymsg("[app_id=target] kill")
    daemon.wait_log(r"recording saved", after=mark, timeout=15)
    daemon.wait_status("idle")
    assert_red_window(frames(out, home / "frames"))
    daemon.assert_healthy()


@pytest.mark.config(NO_COUNTDOWN)
def test_record_window_records_the_focused_one(daemon, home, solid):
    target = solid("target", RED)
    _, _, w, h = target
    out = home / "focused.mp4"
    mark = daemon.mark()
    daemon.spawn("record", "window", "-o", str(out))
    daemon.wait_status("recording", timeout=10)
    assert daemon.cli("record", "stop").returncode == 0
    daemon.wait_log(r"recording saved", after=mark, timeout=15)
    video = frames(out, home / "frames")
    assert_red_window(video)
    assert about(video[0].size, (w, h))
    assert "snapshot of the stream failed" not in daemon.log()[mark:]
    daemon.assert_healthy()


@pytest.mark.config(NO_COUNTDOWN)
def test_the_pointer_is_drawn_over_a_recorded_window(daemon, input, home, solid):
    target = solid("target", RED)
    x, y, w, h = target
    input.move(x + w / 2, y + h / 2)
    out = home / "pointer.mp4"
    mark = daemon.mark()
    daemon.spawn("record", "window", "-o", str(out))
    daemon.wait_status("recording", timeout=10)
    daemon.wait_log(r"drawing the pointer", after=mark)
    assert daemon.cli("record", "stop").returncode == 0
    daemon.wait_log(r"recording saved", after=mark, timeout=15)
    video = frames(out, home / "frames")
    assert_red_window(video)
    last = video[-1]
    width, height = last.size
    around = [
        last.getpixel((width // 2 + dx, height // 2 + dy))
        for dx in range(-16, 17)
        for dy in range(-16, 17)
    ]
    assert not all(map(is_red, around)), "no pointer at the window's centre"
    assert "the first frame wasn't a GPU buffer" not in daemon.log()[mark:]
    daemon.assert_healthy()

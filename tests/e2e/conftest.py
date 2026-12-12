"""Fixtures: the session (built binaries, a running headless compositor), and per test a
daemon with its own config and state, a persistent input connection, and optionally a
key logger. Failures save the screenshot and logs as Bazel test outputs."""

from __future__ import annotations

import os
import re
import shutil
import subprocess
from pathlib import Path

import pytest

from harness import RUNFILES, SCREENIE, Daemon, Game, Input, KeyLog, Session

SESSION = RUNFILES.Rlocation("_main/tools/session.sh")
ARTIFACTS = Path(os.environ["TEST_UNDECLARED_OUTPUTS_DIR"])


@pytest.fixture(scope="session")
def session() -> Session:
    # Use shared-memory captures even on hosts with DMA-BUF support. Developers
    # can opt into the GPU path by setting WLR_RENDERER=gles2.
    started = subprocess.run(
        [SESSION, "start"],
        env={"WLR_RENDERER": "pixman", **os.environ},
        capture_output=True,
        text=True,
        check=True,
    )
    session = Session.load()
    # A daemon left over from development would own the socket.
    subprocess.run(
        [str(SCREENIE), "quit"], env=session.env, capture_output=True, timeout=10, check=False
    )
    yield session
    if "already running" not in started.stdout and not os.environ.get("SCREENIE_E2E_KEEP_SESSION"):
        subprocess.run([SESSION, "stop"], capture_output=True, check=False)


@pytest.fixture(autouse=True)
def clean_desktop(session: Session) -> None:
    """Each test starts with no windows open (a failed one may leave a dialog behind), and
    HEADLESS-1 focused, so new windows open there."""
    session.close_windows()
    session.swaymsg("focus output HEADLESS-1")


@pytest.fixture
def home(tmp_path: Path) -> Path:
    return tmp_path


@pytest.fixture
def daemon(session: Session, home: Path, input: Input, request: pytest.FixtureRequest) -> Daemon:
    """A running daemon with an empty config. Change it with `daemon.config(...)`
    (reloaded within a second) or before starting via the `config` marker.

    Comes with `input`: without a keyboard on the seat nothing gets keyboard focus, and
    the daemon's "has the keyboard" signals never come."""
    daemon = Daemon(session, home)
    marker = request.node.get_closest_marker("config")
    daemon.config(marker.args[0] if marker else "")
    daemon.start()
    yield daemon
    daemon.stop()


@pytest.fixture
def input(session: Session) -> Input:
    """Created before the test opens anything, so there's one keyboard throughout."""
    connection = Input(session)
    yield connection
    connection.close()


@pytest.fixture
def keylog(session: Session, home: Path) -> KeyLog:
    log = KeyLog(session, home / "wev.log")
    yield log
    log.close()


@pytest.fixture
def game(session: Session) -> Game:
    game = Game(session)
    yield game
    game.close()


def pytest_configure(config: pytest.Config) -> None:
    config.addinivalue_line("markers", "config(yaml): the daemon's config.yaml for this test")


@pytest.hookimpl(wrapper=True)
def pytest_runtest_makereport(item: pytest.Item, call: pytest.CallInfo):
    report = yield
    if report.when == "call" and report.failed:
        keep_artifacts(item)
    return report


def keep_artifacts(item: pytest.Item) -> None:
    """Save what the screen looked like and what the daemon said, while it's still up."""
    dest = ARTIFACTS / re.sub(r"[^\w.-]+", "_", item.nodeid)
    shutil.rmtree(dest, ignore_errors=True)
    dest.mkdir(parents=True)
    fixtures = getattr(item, "funcargs", {})
    if session := fixtures.get("session"):
        try:
            session.screenshot(dest / "screen.png")
        except Exception as e:  # noqa: BLE001 - diagnostics only
            (dest / "screen.error").write_text(str(e))
    if daemon := fixtures.get("daemon"):
        (dest / "daemon.log").write_text(daemon.log())
    if keylog := fixtures.get("keylog"):
        shutil.copy(keylog.path, dest / "wev.log")
    if game := fixtures.get("game"):
        (dest / "game.log").write_text("\n".join(game.lines) + "\n")
    item.add_report_section("call", "artifacts", str(dest))

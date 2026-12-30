#!/usr/bin/env python3
"""Offline: python3 -m unittest discover -s scripts/harbor -p 'test_*.py'."""
import contextlib
import io
import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import bench  # noqa: E402
import leftover  # noqa: E402


def claude(*turns):
    """A Messages body whose history made these calls, one tuple per turn."""
    messages = [{"role": "user", "content": "task"}]
    for ids in turns:
        messages.append({"role": "assistant", "content": [
            {"type": "tool_use", "id": i, "name": "Bash", "input": {}} for i in ids]})
        messages.append({"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": i, "content": "x"} for i in ids]})
    return {"model": "m", "messages": messages}


def codex(*turns):
    items = [{"type": "message", "role": "user", "content": "task"}]
    for ids in turns:
        items += [{"type": "function_call", "call_id": i, "name": "shell"} for i in ids]
        items += [{"type": "function_call_output", "call_id": i, "output": "x"} for i in ids]
    return {"model": "m", "input": items}


class UnderWayTests(unittest.TestCase):
    def found(self, *bodies):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "bodies.jsonl"
            path.write_text("".join(
                json.dumps({"request_id": str(i), "dir": "client->proxy",
                            "body": json.dumps(body)}) + "\n"
                for i, body in enumerate(bodies)) + '{"dir": "client->proxy", "bo')
            return leftover.requests_under_way(path)

    def test_an_agent_of_this_run_is_never_one(self):
        for body in (claude, codex):
            with self.subTest(body.__name__):
                self.assertEqual(self.found(
                    body(), body(["a", "b"]), body(["a", "b"], ["c"]),
                    # The first turns compacted away, or a fork of it.
                    body(["c"], ["d"]), body(["d"], ["e"], ["f"])), set())

    def test_one_already_at_work_is_and_stays_one(self):
        for body in (claude, codex):
            with self.subTest(body.__name__):
                self.assertEqual(self.found(
                    body(["a"]), body(["x"], ["y"]), body(["a"], ["b"]),
                    body(["x"], ["y"], ["z"]), body(["z"])), {"1", "3", "4"})

    def test_chat_completions_calls_are_read_too(self):
        body = {"messages": [{"role": "user", "content": "t"}]}
        for i in "xy":
            body["messages"] += [{"role": "assistant", "content": None, "tool_calls": [{"id": i}]},
                                 {"role": "tool", "tool_call_id": i, "content": "r"}]
        self.assertEqual(self.found(body), {"0"})

    def test_no_capture_finds_nothing(self):
        self.assertEqual(leftover.requests_under_way("/nowhere/bodies.jsonl"), set())

    def test_a_ping_goes_with_its_request(self):
        rows = [{"request_id": i} for i in ("1", "1.keepwarm2", "10", None)]
        kept, left = leftover.split(rows, {"1"})
        self.assertEqual([r["request_id"] for r in left], ["1", "1.keepwarm2"])
        self.assertEqual([r["request_id"] for r in kept], ["10", None])


class AimedTests(unittest.TestCase):
    LABEL = "/tmp/a.json,/home/x/harbor/src/harbor/environments/docker/docker-compose-prebuilt.yaml"

    def ask(self, answers, ps=0):
        def run(*args):
            if args[0] == "ps":
                return ps, "".join(f"{n}\t{self.LABEL}\n" for n in answers) + "db\t/srv/compose.yaml\n"
            self.assertNotEqual(args[1], "db")
            return answers[args[1]]
        return leftover.aimed_at("172.17.0.1:8817", run)

    def test_only_a_container_whose_process_has_the_address(self):
        self.assertEqual(self.ask({"busy": (0, "/proc/7/environ\nasked\n"), "idle": (0, "asked\n"),
                                   "no-shell": (126, ""), "hung": (None, "")}),
                         (["busy"], ["no-shell", "hung"]))

    def test_no_docker_is_no_obstacle(self):
        self.assertEqual(self.ask({}, ps=None), ([], []))

    @unittest.skipUnless(os.path.isdir("/proc/self"), "needs /proc")
    def test_the_command_finds_a_process_and_shows_no_value(self):
        address = "192.0.2.1:8817"
        env = dict(os.environ, SOME_URL=f"http://{address}", SOME_KEY="sk-secret")
        child = subprocess.Popen(["sleep", "30"], env=env)
        def run(*args):
            if args[0] == "ps":
                return 0, f"here\t{self.LABEL}\n"
            out = subprocess.run(args[2:], capture_output=True, text=True, check=False).stdout
            self.assertNotIn("sk-secret", out)
            return 0, out
        try:
            self.assertEqual(leftover.aimed_at(address, run), (["here"], []))
        finally:
            child.kill()
            child.wait()
        self.assertEqual(leftover.aimed_at(address, run), ([], []))

    def test_a_run_stops_unless_told_otherwise(self):
        cfg = SimpleNamespace(advertise_host="172.17.0.1", port=8817)
        with contextlib.redirect_stdout(io.StringIO()) as out:
            bench.refuse_leftover_agents(cfg, lambda _: ([], []))
            self.assertEqual(out.getvalue(), "")
            with mock.patch.dict(os.environ, {"ALLOW_LEFTOVER": ""}), \
                    self.assertRaisesRegex(SystemExit, "docker rm -f busy"):
                bench.refuse_leftover_agents(cfg, lambda _: (["busy"], []))
            with mock.patch.dict(os.environ, {"ALLOW_LEFTOVER": "1"}):
                bench.refuse_leftover_agents(cfg, lambda _: (["busy"], []))


if __name__ == "__main__":
    unittest.main()

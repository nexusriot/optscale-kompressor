"""Agents an earlier, aborted Harbor run left behind.

Stopping Harbor does not stop its task containers. The agents in them keep
calling the address they were given, and the next run's proxy, on the same
address, answers and records them: three such conversations were $0.50 of the
$7.16 that run 3.1.1 `keepwarm_check` reported (2026-12-30).

`aimed_at` finds them before a run starts. `requests_under_way` finds, after
one, what got through all the same.
"""
import json
import subprocess

# What Harbor's own compose files are called, in the label compose puts on
# every container it starts.
HARBOR_COMPOSE = "/harbor/environments/docker/"


def docker(*args, timeout=20):
    """(exit code, output) of one docker command; None where it did not run."""
    try:
        done = subprocess.run(["docker", *args], capture_output=True, text=True,
                              timeout=timeout, check=False)
    except (OSError, subprocess.TimeoutExpired):
        return None, ""
    return done.returncode, done.stdout


def aimed_at(address, run=docker):
    """(aimed, unknown): the running Harbor containers with a process that was
    given `address` (host:port), and those that could not be asked.

    Asked of the processes' environment, which is where Harbor puts the base
    URL. Only `grep -l` runs, so no value in it, the API key included, is ever
    read out. A container that is merely up is no danger, and one that belongs
    to a run on another port is none of ours.
    """
    code, out = run("ps", "--format",
                    '{{.Names}}\t{{.Label "com.docker.compose.project.config_files"}}')
    if code != 0:
        return [], []
    names = [line.split("\t")[0] for line in out.splitlines()
             if HARBOR_COMPOSE in line.partition("\t")[2]]
    aimed, unknown = [], []
    for name in names:
        # The trailing marker says the shell ran to the end: grep's own status
        # is an error whenever a process exits while it looks.
        code, out = run("exec", name, "sh", "-c",
                        'grep -lsaF -- "$1" /proc/[0-9]*/environ; command -v grep >/dev/null'
                        ' && echo asked', "sh", address)
        if "/environ" in out:
            aimed.append(name)
        elif code != 0 or "asked" not in out:
            unknown.append(name)
    return aimed, unknown


def tool_turns(body):
    """The ids of the tool calls in a request's history, one set per turn."""
    turns, open_turn = [], False

    def call(ident):
        nonlocal open_turn
        if not open_turn:
            turns.append(set())
            open_turn = True
        if ident:
            turns[-1].add(ident)

    items = body.get("messages")
    items = items if isinstance(items, list) else body.get("input")
    for item in items if isinstance(items, list) else []:
        if not isinstance(item, dict):
            continue
        kind = item.get("type")
        if kind in ("function_call", "custom_tool_call", "local_shell_call"):
            call(item.get("call_id"))
        elif str(kind).endswith("_call_output") or item.get("role") in ("user", "tool"):
            open_turn = False
        for part in item.get("tool_calls") or []:
            call(part.get("id"))
        content = item.get("content")
        for part in content if isinstance(content, list) else []:
            if isinstance(part, dict) and part.get("type") == "tool_use":
                call(part.get("id"))
    return [turn for turn in turns if turn]


def requests_under_way(capture):
    """The ids of the captured requests that belong to conversations already
    under way when the run began.

    An agent of this run sends its first tool call back before its second
    exists, so its history never arrives with two turns of calls none of which
    was seen before. One that was at work before the proxy started does. After
    a compaction, a fork or a change of model the calls kept are known ones.

    A leftover that had made one call at most is not told apart, and neither is
    anything where there is no capture.
    """
    seen, foreign, found = set(), set(), set()
    try:
        handle = open(capture, encoding="utf-8")
    except OSError:
        return found
    with handle:
        for line in handle:
            if '"client->proxy"' not in line:
                continue
            try:
                record = json.loads(line)
                if record.get("dir") != "client->proxy":
                    continue
                body = json.loads(record["body"])
            except (ValueError, KeyError, TypeError):
                continue
            turns = tool_turns(body) if isinstance(body, dict) else []
            ids = set().union(*turns)
            if ids & foreign or (len(turns) > 1 and not ids & seen):
                foreign |= ids
                found.add(record.get("request_id"))
            else:
                seen |= ids
    return found


def split(rows, requests):
    """`rows` without, and only, those of `requests` and their pings."""
    kept, left = [], []
    for row in rows:
        ident = str(row.get("request_id") or "").partition(".keepwarm")[0]
        (left if ident in requests else kept).append(row)
    return kept, left

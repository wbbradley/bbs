"""A fake ACP agent for reply mailbox tests; no accounts or model calls.

It records each prompt in mailbox-prompts.jsonl and answers with
`answer: LAST LINE`. A prompt containing HOLD waits for a file named
`release` first; one containing FAILTURN fails.
"""

import json
import sys
import time
from pathlib import Path


def out(msg):
    sys.stdout.write(json.dumps(msg) + "\n")
    sys.stdout.flush()


session = "mailbox-session"
for line in sys.stdin:
    msg = json.loads(line)
    method, mid, params = msg.get("method"), msg.get("id"), msg.get("params", {})
    if method == "initialize":
        out({"jsonrpc": "2.0", "id": mid, "result": {
            "protocolVersion": 1, "agentCapabilities": {"loadSession": True}, "authMethods": []}})
    elif method in ("session/new", "session/load"):
        result = {"sessionId": session} if method == "session/new" else {}
        out({"jsonrpc": "2.0", "id": mid, "result": result})
    elif method == "session/prompt":
        text = params["prompt"][0]["text"]
        with open("mailbox-prompts.jsonl", "a") as f:
            f.write(json.dumps(text) + "\n")
        if "FAILTURN" in text:
            out({"jsonrpc": "2.0", "id": mid, "error": {"code": -32603, "message": "model gone"}})
            continue
        if "HOLD" in text:
            while not Path("release").exists():
                time.sleep(0.02)
        last = text.rstrip().splitlines()[-1]
        out({"jsonrpc": "2.0", "method": "session/update", "params": {
            "sessionId": session, "update": {
                "sessionUpdate": "agent_message_chunk",
                "content": {"type": "text", "text": "answer: " + last + "\n"}}}})
        out({"jsonrpc": "2.0", "id": mid, "result": {"stopReason": "end_turn"}})
    elif mid is not None:
        out({"jsonrpc": "2.0", "id": mid, "error": {"code": -32601, "message": method}})

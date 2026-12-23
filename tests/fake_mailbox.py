"""A fake ACP agent for reply mailbox tests; no accounts or model calls.

It records each prompt in mailbox-prompts.jsonl and answers with
`answer: LAST LINE`. A prompt containing HOLD waits until the test writes to
the FIFO `release` first; one containing FAILTURN fails, one containing
CANCELTURN ends as cancelled, and one containing SILENT says nothing.
"""

import json
import sys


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
            with open("release") as release:
                release.read()
        last = text.rstrip().splitlines()[-1]
        if "SILENT" not in text:
            out({"jsonrpc": "2.0", "method": "session/update", "params": {
                "sessionId": session, "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": {"type": "text", "text": "answer: " + last + "\n"}}}})
        stop = "cancelled" if "CANCELTURN" in text else "end_turn"
        out({"jsonrpc": "2.0", "id": mid, "result": {"stopReason": stop}})
    elif mid is not None:
        out({"jsonrpc": "2.0", "id": mid, "error": {"code": -32601, "message": method}})

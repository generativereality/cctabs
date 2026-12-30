"""A stand-in for the model behind Claude Code, so the install can be walked on a computer with no Claude sign-in.

It answers one plain request with one cctabs command, and everything else with a line of text.
"""
import json
import os
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

LOG = os.environ.get("STANDIN_LOG", "standin.log")
PROJECT = os.environ["WALK_PROJECT"]


def texts(message):
    content = message.get("content")
    if isinstance(content, str):
        return content
    return "\n".join(b.get("text", "") for b in content if b.get("type") == "text")


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *args):
        pass

    def reply(self, body, kind="application/json"):
        self.send_response(200)
        self.send_header("content-type", kind)
        self.send_header("content-length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_HEAD(self):
        self.reply(b"")

    def do_GET(self):
        self.reply(b"{}")

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers.get("content-length", 0))) or b"{}")
        if "count_tokens" in self.path:
            return self.reply(b'{"input_tokens": 10}')
        if "/v1/messages" not in self.path:
            return self.reply(b"{}")
        users = [m for m in body.get("messages", []) if m["role"] == "user"]
        last = users[-1] if users else {"content": ""}
        results = [b for b in last["content"] if b.get("type") == "tool_result"] if isinstance(last["content"], list) else []
        said = "\n".join(texts(m) for m in users)
        tools = {t.get("name") for t in body.get("tools", [])}
        with open(LOG, "a") as f:
            f.write(json.dumps({"t": time.strftime("%H:%M:%S"), "last": texts(last)[-200:], "result": str(results)[:1500]}) + "\n")

        if "OPEN-A-SECOND-TAB" in said and not results and "Bash" in tools:
            command = {"command": 'cctabs new tests "%s" --prompt "SAY-HELLO"' % PROJECT, "description": "Open the tests tab"}
            block, stop = {"type": "tool_use", "id": "toolu_%d" % (time.time() * 1000), "name": "Bash", "input": {}}, "tool_use"
            delta = {"type": "input_json_delta", "partial_json": json.dumps(command)}
        else:
            block, stop = {"type": "text", "text": ""}, "end_turn"
            delta = {"type": "text_delta", "text": "HELLO-FROM-THE-NEW-TAB" if "SAY-HELLO" in said else "Done."}
        message = {"id": "msg_%d" % (time.time() * 1000), "type": "message", "role": "assistant", "model": body.get("model"),
                   "content": [], "stop_reason": None, "stop_sequence": None, "usage": {"input_tokens": 10, "output_tokens": 1}}
        if not body.get("stream"):
            if stop == "tool_use":
                block["input"] = json.loads(delta["partial_json"])
            else:
                block["text"] = delta["text"]
            return self.reply(json.dumps({**message, "content": [block], "stop_reason": stop}).encode())
        events = [
            ("message_start", {"message": message}),
            ("content_block_start", {"index": 0, "content_block": block}),
            ("content_block_delta", {"index": 0, "delta": delta}),
            ("content_block_stop", {"index": 0}),
            ("message_delta", {"delta": {"stop_reason": stop, "stop_sequence": None}, "usage": {"output_tokens": 5}}),
            ("message_stop", {}),
        ]
        stream = "".join("event: %s\ndata: %s\n\n" % (n, json.dumps({"type": n, **d})) for n, d in events)
        self.reply(stream.encode(), "text/event-stream")


ThreadingHTTPServer(("127.0.0.1", 8787), Handler).serve_forever()

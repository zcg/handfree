import json, os, sys, time

def send(message):
    sys.stdout.write(json.dumps(message) + "\n")
    sys.stdout.flush()

print("starting up", file=sys.stderr)
for line in sys.stdin:
    m = json.loads(line)
    method, params = m.get("method"), m.get("params") or {}
    if method == "initialize":
        send({"jsonrpc": "2.0", "id": m["id"], "result": {"protocolVersion": params["protocolVersion"],
              "capabilities": {"tools": {}}, "serverInfo": {"name": "fake", "version": "1"}}})
    elif method == "tools/list":
        if not params.get("cursor"):
            send({"jsonrpc": "2.0", "id": m["id"], "result": {"nextCursor": "page-2", "tools": [
                {"name": "echo", "description": "Say it back.\nSecond line.", "inputSchema": {
                    "type": "object", "properties": {"text": {"type": "string"}}, "required": ["text"]}}]}})
        else:
            send({"jsonrpc": "2.0", "id": m["id"], "result": {"tools": [
                {"name": "fail", "description": "Always fails."}]}})
    elif method == "tools/call":
        send({"jsonrpc": "2.0", "method": "notifications/message", "params": {"level": "info", "data": "working"}})
        send({"jsonrpc": "2.0", "id": "srv-1", "method": "roots/list"})          # the server asks something itself
        answer = json.loads(sys.stdin.readline())
        args = params.get("arguments") or {}
        if params["name"] == "pid":
            send({"jsonrpc": "2.0", "id": m["id"], "result": {"content": [{"type": "text", "text": str(os.getpid())}]}})
        elif params["name"] == "echo":
            text = f"{args.get('text')} | roots: {answer['error']['code']} | token: {os.environ.get('FAKE_TOKEN')}"
            send({"jsonrpc": "2.0", "id": m["id"], "result": {"content": [{"type": "text", "text": text}]}})
        elif params["name"] == "fail":
            send({"jsonrpc": "2.0", "id": m["id"], "result": {"isError": True, "content": [
                {"type": "text", "text": "it broke"}]}})
        elif params["name"] == "chatty":
            for n in range(16):
                send({"jsonrpc": "2.0", "method": "notifications/progress", "params": {"progress": n}})
                time.sleep(0.05)
            send({"jsonrpc": "2.0", "id": m["id"], "result": {"content": [
                {"type": "text", "text": "late"}]}})
        else:
            send({"jsonrpc": "2.0", "id": m["id"], "error": {
                "code": -32602, "message": "Unknown tool: " + params["name"]}})

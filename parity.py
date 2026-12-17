"""Compare native and installed Telegram sends through the isolated mock worker."""
import argparse
from contextlib import contextmanager
import hashlib
import json
from pathlib import Path
import subprocess
import sys
import tempfile
from unittest.mock import patch

ORIGIN = "https://api.telegram.org"
TOKEN = "123456:fixture_Telegram-sentinel"
NATIVE = "integration.telegram"
SEND = dict(operation="send", body="{{ $json }}")
ITEM = dict(chat_id=-1001234567890, text="Grüße 世界 👋", disable_notification=True,
            reply_markup={"inline_keyboard": [[{"text": "OK", "callback_data": "ok"}]]})
BODY = dict(ok=True, result=dict(message_id=42, chat={"id": ITEM["chat_id"]}, text=ITEM["text"]))


@contextmanager
def diagnostics(api):
    """Capture child logs and raw OTLP span exports locally, without printing either."""
    collector = """
    const server = require('node:http2').createServer();
    server.on('stream', (stream, headers) => {
        stream.on('data', chunk => process.stderr.write(chunk));
        stream.on('end', () => {
            stream.respond({':status':200,'content-type':'application/grpc'}, {waitForTrailers:true});
            stream.on('wantTrailers', () => stream.sendTrailers({'grpc-status':'0'}));
            stream.end(Buffer.alloc(5));
        });
    });
    server.listen(0, '127.0.0.1', () => console.log(server.address().port));
    """
    with tempfile.TemporaryFile() as logs, tempfile.TemporaryFile() as spans, \
            subprocess.Popen(["node", "-e", collector], stdout=subprocess.PIPE, stderr=spans) as child:
        try:
            port = int(child.stdout.readline())

            @contextmanager
            def process(binary, env, cwd):
                env = dict(env, OTEL_EXPORTER_OTLP_ENDPOINT=f"http://127.0.0.1:{port}",
                           OTEL_BSP_SCHEDULE_DELAY="100")
                with subprocess.Popen([binary], env=env, cwd=cwd, stdout=logs, stderr=logs) as proc:
                    try:
                        yield proc
                    finally:
                        proc.terminate()
                        try:
                            proc.wait(timeout=10)
                        except subprocess.TimeoutExpired:
                            proc.kill()

            with patch.object(api.cutover, "process", process):
                yield
        finally:
            child.terminate()
        for stream in (logs, spans):
            stream.seek(0)
            data = stream.read()
            assert data and TOKEN.encode() not in data
            if stream is spans:
                assert b"integration.operation" in data
        print("Logs and OTLP spans clean")


def smoke(kind, recipe):
    return {"format": 1, "variables": {}, "flows": [{
        "key": "56bd1c10-77be-4a2c-a0eb-1595bf2aeb34", "name": "Telegram · send message",
        "credentials": [{"type": recipe, "name": "Telegram smoke bot"}],
        "settings": {"tags": ["node-smoke-test"]},
        "definition": {"edges": [{"from": "start", "to": "send"}], "nodes": [
            {"id": "start", "type": "trigger.start", "position": {"x": 0, "y": 0}, "config": {}},
            {"id": "send", "type": kind, "position": {"x": 270, "y": 0},
             "config": dict(SEND, credential="rustmation:credential:0")}
        ]}}]}


def check(api, args):
    calls = []
    mode = "send"

    def respond(method, path, headers, raw):
        assert method == "POST" and path == f"/bot{TOKEN}/sendMessage"
        assert headers["x-fixture-origin"] == ORIGIN and "Authorization" not in headers
        assert headers["Content-Type"] == "application/json"
        calls.append(raw)
        if mode == "redirect":
            return 307, {}, {"Location": "https://other.invalid/"}
        if mode == "echo":
            return 200, {"url": ORIGIN + path}, {"X-Echo": ORIGIN + path}
        if mode in ("denied", "rate"):
            status = 403 if mode == "denied" else 429
            return status, dict(ok=False, error_code=status, description="Rejected " + ORIGIN + path)
        if mode == "invalid":
            return 200, b"not-json"
        if mode == "empty":
            return 204, b""
        if mode == "lost":
            return None, None
        return 200, BODY, {"X-Request-Id": "fixture"}

    def native(call):
        return call("CredentialService/CreateCredential", name="Native", type="telegramBot",
                    fields=dict(origin=ORIGIN, token=TOKEN))["credential"]["id"]

    if args.migration:
        with api.tenant(respond) as call:
            rows = api.native_resume(call, NATIVE, dict(SEND, credential=native(call)), [ITEM])
            assert rows[0]["body"] == BODY
    with api.tenant(respond) as call:
        plugin = api.install(call, args.bundle, "wormation/plugin-telegram" if args.marketplace else None)
        kind, = plugin["kinds"]
        request, = plugin["credentialRequests"]
        recipe = request["id"]
        print(kind, recipe, hashlib.sha256(args.bundle.read_bytes()).hexdigest(), flush=True)
        activation = dict(package="telegram", version=plugin["version"], installation=plugin["installation"],
                          enabled=True, hosts=["api.telegram.org"], approvedTypes=[recipe], acknowledgeUnsigned=True)
        call("PluginService/SetPluginActivation", **activation)
        draft = smoke(kind, recipe)
        if args.marketplace:
            assert json.loads(Path("smoke.json").read_text()) == draft
        credential = call("CredentialService/CreateCredential", name="Telegram smoke bot", type=recipe,
                          fields=dict(token=TOKEN))["credential"]["id"]
        flow_id, = call("VersionService/ImportBundle", bundleJson=json.dumps(draft))["flowIds"]
        accounts = [(NATIVE, native(call)), (kind, credential)]
        for mode, config, count, ok in [
            ("send", SEND, 1, True), ("default", {}, 1, True),
            ("embedded", dict(body='{"chat_id":{{ $json.chat_id }},"text":"{{ $json.text }}"}'), 1, True),
            ("malformed", dict(body="{"), 0, False), ("invalid", SEND, 1, False),
            ("empty", SEND, 1, True), ("redirect", SEND, 1, False),
            ("denied", SEND, 1, False), ("rate", SEND, 1, False),
            ("echo", SEND, 1, True), ("lost", SEND, 1, False), ("batch", SEND, 16, True)
        ]:
            pair = []
            for node, account in accounts:
                calls.clear()
                items = [dict(ITEM, text=str(i)) for i in range(count)] if mode == "batch" else [ITEM]
                result = api.run(call, node, dict(config, credential=account), items)
                assert TOKEN not in json.dumps(result), (mode, node)
                assert len(calls) == count and result["status"] == ("succeeded" if ok else "failed"), (
                    mode, node, len(calls), result.get("error"))
                rows = json.loads(result.get("itemsJson") or "[]")
                for row in rows:
                    row["headers"].pop("date", None)
                if mode in ("send", "batch"):
                    assert list(map(json.loads, calls)) == items
                    assert [row["body"] for row in rows] == [BODY] * count
                pair.append((calls.copy(), rows))
            assert pair[0] == pair[1], mode
            print(mode, count, "requests per implementation", flush=True)
        calls.clear()

        def withdraw():
            call("PluginService/SetPluginActivation", **dict(activation, approvedTypes=[]))

        result = api.resume_snapshot(call, kind, dict(SEND, credential=credential), [ITEM], before_resume=withdraw)
        assert result["status"] == "failed" and not calls and TOKEN not in json.dumps(result)
        call("PluginService/SetPluginActivation", **activation)
        if args.migration:
            for invalid in [dict(baseUrl="https://other.invalid"), dict(query=[dict(name="text", value="a")])]:
                flow = call("FlowService/CreateFlow", name="Telegram blocker")["flow"]
                start, = flow["nodes"]
                config = dict(SEND, credential=accounts[0][1], **invalid)
                flow.update(nodes=[start, dict(id="step", type=NATIVE, configJson=json.dumps(config))],
                            edges=[{"from": start["id"], "to": "step"}])
                saved = call("FlowService/SaveFlow", flow=flow, expectedDraftVersion=flow["draftVersion"])["flow"]
                preview = call("FlowService/ReviewPluginReplacement", flowId=saved["id"], nodeId="step",
                               draftVersion=saved["draftVersion"], credentialId=credential)
                assert preview["blockers"] and not preview.get("review")
            api.migration(call, accounts, SEND, activation)
            assert not calls
        exported = call("VersionService/ExportBundle", flowIds=[flow_id])["bundleJson"]
        assert TOKEN not in exported and credential not in exported and kind in exported
        api.check_second_version(call, args.bundle, activation, flow_id)
        other = call("TeamService/CreateTenant", name="Second", slug="second")["tenantId"]
        call("TeamService/SwitchTenant", tenantId=other)
        assert not call("PluginService/ListPlugins").get("plugins")
        try:
            api.run(call, kind, dict(SEND, credential=credential), [ITEM])
        except RuntimeError as err:
            assert TOKEN not in str(err)
        else:
            raise AssertionError("foreign Telegram node unexpectedly admitted")
        assert not calls
        if args.export_smoke:
            args.export_smoke.write_text(json.dumps(draft, ensure_ascii=False, indent=2) + "\n")


if __name__=="__main__":
    parser=argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--wormation",type=Path,default=Path("../../wormation"))
    parser.add_argument("--bundle",type=Path,default=Path("target/telegram.wormation-plugin"))
    parser.add_argument("--export-smoke",type=Path)
    parser.add_argument("--migration",action="store_true")
    parser.add_argument("--marketplace",action="store_true")
    args=parser.parse_args()
    sys.path.insert(0,str(args.wormation.resolve()/"crates/plugin-host/fixtures"))
    import integration
    with diagnostics(integration):
        check(integration,args)

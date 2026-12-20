# Telegram for Wormation

`telegram.messages` sends one Telegram Bot API `sendMessage` request per input
item. Use Wormation v0.31.0 or later with protocol 0.3 activated on the fleet.
Verify the bundle SHA-256 against its release digest and approve
`api.telegram.org` and the package's Telegram Bot credential.

Create a **new package Telegram Bot credential** using the token from BotFather.
The host inserts the secret only for POST to the fixed `sendMessage` route.
Never put the token in the URL, payload or workflow. Native `telegramBot`
credentials cannot be selected directly.

Import `smoke.json`, bind the new credential and use a test chat where the
bot can send messages. Supply one item, replacing the example chat ID:

```json
{"chat_id":-1001234567890,"text":"Hello 👋","disable_notification":true}
```

The smoke flow uses `{{ $json }}` as the complete JSON payload. Map only
the desired fields upstream. In 0.2.0 check `{{ $json.ok }}` and read
`{{ $json.result.message_id }}` or `{{ $json.result.chat.id }}` on success.
HTTP 200 with `ok: false` is a receipt; a failed HTTP status fails the send.
Check delivery before retrying an uncertain send: retries can duplicate messages.

## Upgrading from 0.1.0

Approve and enable 0.2.0 separately. Keep the old version and its credential
grants for existing runs. In a draft, bind the bot and remove the outer `body`
from expressions such as `{{ $json.body.result.message_id }}`. Alternatively
select **Raw data (full response)** (`useRawData: true`) to keep one
`{status, headers, body}` per send. This setting never changes the POST.
By default, top-level lists fan out once, `[]` skips following steps, null
becomes `{}`, and scalar values and non-object elements use `value`. Output
is limited to 100,000 items and 16 MiB across windows. Review downstream
counts before publishing. To roll back, restore the pinned revision without
replaying sends.

For native `integration.telegram` drafts, preview the replacement and rebind
the credential before publishing. Keep custom endpoints and nonempty query
lists native; the secret path accepts no query string. Use the JSON body for
optional message fields. Keep workloads above 1,024 items or 10 MiB per body
native. The worker deadline and total output budget span the batch.

## Verification

Run `cargo test --locked`, `cargo clippy --locked --all-targets -- -D warnings`
and `sh build.sh`, then:

```sh
wormation-server plugin pack --manifest manifest.toml --component plugin.wasm --output target/telegram.wormation-plugin
python3 -B parity.py --wormation ../../wormation
```

The core checkout must have the debug server, Admin UI tools and isolated
worker built by `python3 crates/plugin-host/fixtures/mock_worker.py`.
Parity uses Docker, Node.js (local trace collector) and disposable tenants;
authenticated requests go to loopback. Add `--bundle PATH --export-smoke smoke.json`
for a CI candidate. The native replacement catalog still targets 0.1.0;
use its tagged parity script and published bundle for `--migration`.

Releases use the [Wormation release action](https://github.com/wormation/plugin-release-action) on version tags matching the package manifest.

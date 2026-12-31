# Add Reddit or YouTube

Start with the [CLI setup](../../README.md#install-the-dbs-cli). Work from the directory containing `dbs.toml`. Uncomment the desired source block and its settings. If you only want that source, set `enabled = false` under `[sources.raindrop]`.

Reddit needs Python 3, Playwright and Chromium. YouTube needs yt-dlp. Check `dbs connectors describe reddit` or `dbs connectors describe youtube` for current settings.

Run `dbs serve --allow-setup` locally and use the login control for the source. Keep that terminal open. The UI records the session path in `.env`. Treat browser profiles, cookies and capture archives like passwords. Keep them private and outside version control.

For a headless host, run `dbs capture reddit` or `dbs capture youtube` on a desktop configured for that source. Import the resulting file in the host's web UI. Reddit's saved listing stops at roughly 1,000 items.

## Reddit login and captchas

"Sign in here" runs a headless browser on the server, and some sites may challenge
that with a captcha. If that happens for Reddit, run `dbs capture reddit` on a
computer with a screen, then Import the `.zip` it writes on the API keys page
(`REDDIT_SESSION_DIR`). Don't zip an everyday browser profile: it can hold
sessions for unrelated sites.

## Verify the backup

Stop the server or open another terminal in the same data directory with dbs on PATH. Run `dbs backup --all`, then `dbs status` and `dbs items --limit 20`. If a connector is missing, check `dbs connectors list -v` against the [inventory](../reference/connectors.md).

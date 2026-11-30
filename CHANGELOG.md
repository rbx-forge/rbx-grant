# Changelog

## [Unreleased]

First release.

- Grants a universe permission to use assets by id, through Open Cloud's `asset-permissions-api`, with `grantToDependencies` on (`--no-dependencies` turns it off) and `enableDeepAccessCheck` on.
- Ids come from the command line, from `--file <path>` (whitespace, commas or newlines, `#` comments), or, when neither gives any, from `assets = [...]` in `rbxgrant.toml`. Repeated ids are sent once.
- The target is `--universe-id <id>` (or `--universe`), or `--env <name>` resolved through `rbxplace.toml`. Exactly one is required.
- Sends at most 50 assets per request, the most Roblox takes, one request after another.
- Reads each asset's outcome from the body: Roblox answers 200 to a request where some assets failed, and lists those in `errors`. One line per asset, granted or the code Roblox returned, with a plain explanation for `AssetNotFound` and the code as Roblox wrote it otherwise. Exits non-zero when any asset was not granted, and says that running the same command again is safe.
- Asks before sending, with the count, the target universe, and that a grant cannot be revoked. `--yes` skips the question, and a run that cannot ask refuses without it. `--dry-run` prints the plan and sends nothing.
- A 403 names the `asset-permissions:write` scope and who can grant: a user's key, whose user has rights on the assets and edit access to the universe. A 429, a 5xx, a timeout or a failed connection is retried with backoff, then reported.
- `--json` prints one document with `schema_version` on stdout.
- The API key comes from `--api-key` / `-a` or `RBX_API_KEY`. An empty or blank value counts as no key. The key is never printed.

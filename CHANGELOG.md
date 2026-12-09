# Changelog

## [Unreleased]

### Changed

- Built on rbx-core 0.5.2 (was 0.5.1), like the other rbx-forge tools. Nothing changes in what
  rbx-grant does: 0.5.2 only fixes how an empty cookie is read, and rbx-grant uses API keys only.

## [0.1.1] - 2026-12-07

### Security

- `serde_json` 1.0.157, for RUSTSEC-2026-0649 (a `RawValue` deserialized from a map skipped JSON
  validation) and RUSTSEC-2026-0650 (parsing untrusted input could overflow the stack).

## [0.1.0] - 2026-11-30

First release.

- Grants a universe permission to use assets by id, through Open Cloud's `asset-permissions-api`, with `grantToDependencies` on (`--no-dependencies` turns it off) and `enableDeepAccessCheck` on.
- Ids come from the command line, from `--file <path>` (whitespace, commas or newlines, `#` comments, a leading BOM ignored), or, when neither gives any, from `assets = [...]` in `rbxgrant.toml`. Repeated ids are sent once.
- The target is `--universe-id <id>` (or `--universe`), or `--env <name>` resolved through `rbxplace.toml`. Exactly one is required.
- Sends at most 50 assets per request, the most Roblox takes, one request after another.
- Reads each asset's outcome from the body: Roblox answers 200 to a request where some assets failed, and lists those in `errors`. One line per asset, granted or the code Roblox returned, with a plain explanation for `AssetNotFound` and the code as Roblox wrote it otherwise. An error about an asset the request did not name (a dependency, most likely) or about no asset is shown on its own line with Roblox's code and text. Exits non-zero when any asset was not granted or any such error came back, and says that running the same command again is safe.
- Asks before sending, with the ids (the first 20, then a count of the rest), the count, the target universe, and that a grant cannot be revoked. `--yes` skips the question, and a run that cannot ask refuses without it. `--dry-run` prints the plan and sends nothing.
- A 403 names the `asset-permissions:write` scope, says it can also be an IP restriction on the key or a user with no access to the universe, and says who can grant: a user's API key (one created by a user account, not a group), whose user has rights on the assets and edit access to the universe. A 429, a 5xx, a timeout or a failed connection is retried with backoff, then reported.
- `--json` prints one document with `schema_version` on stdout, also when the run stops before sending. Roblox's text (`roblox_message`) is kept apart from the tool's explanation (`hint`).
- The API key comes from `--api-key` / `-a` or `RBX_API_KEY`. An empty or blank value counts as no key. The key is never printed.

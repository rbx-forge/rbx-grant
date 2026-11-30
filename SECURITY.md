# Security policy

`rbx-grant` handles an Open Cloud API key, and what it does with it cannot be
undone: Roblox offers no way to revoke a permission granted to a universe.
That makes the threat model worth stating.

## Reporting a vulnerability

Report it privately, through GitHub: on this repository, open the **Security**
tab and choose **Report a vulnerability**, or go straight to
<https://github.com/rbx-forge/rbx-grant/security/advisories/new>.

Do not open a public issue for a vulnerability. Do not paste a real API key
into a report: a redacted reproduction is always enough.

What helps: the `rbx-grant --version`, the command you ran, what you expected,
what happened, and why it is a security problem rather than a bug. A proof of
concept is welcome but never required.

**What to expect.** This is a solo-maintained project. An acknowledgement
within a week is the realistic commitment; a fix lands as fast as the severity
warrants. You will be credited in the advisory and the changelog unless you
ask otherwise. There is no bounty program.

## Supported versions

Only the latest release. At 0.x, fixes go out as a new release rather than
being backported.

## What counts

In scope:

- The API key written to disk, logged, printed, or sent to any host other
  than `apis.roblox.com`.
- A grant sent without a confirmation: on a run that was not given `--yes`
  and had nobody to ask, or on a `--dry-run`.
- A grant sent for an asset or a universe other than the ones the run named
  and printed.
- Dependency vulnerabilities with a plausible path to any of the above.

Out of scope:

- An API key reaching what it is allowed to reach, or a grant the key's
  owner was entitled to make.
- Anything requiring an attacker who already has your credentials, or write
  access to your machine.
- Rate limits, quotas, and Roblox-side API behavior. Report those to Roblox.

## Verifying a download

Each release archive carries a build provenance attestation, a signed
statement of which workflow run and commit produced it:

```sh
gh attestation verify rbx-grant-v0.0.0-x86_64-unknown-linux-gnu.zip --repo rbx-forge/rbx-grant
```

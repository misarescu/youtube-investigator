# Security policy

## Supported versions

Security fixes go into the latest release (currently 1.7). Earlier releases, including the Python-only 0.x line, are not patched. Upgrade before reporting.

## Reporting a vulnerability

Report privately. Open the repository's **Security** tab and choose **Report a vulnerability** to reach the maintainers through GitHub's private advisory form. If that form is not offered, open an issue that asks for a private contact and gives no technical detail.

Leave real API keys, OAuth tokens, bearer keys, private media and third-party transcript text out of a report. A synthetic input that reproduces the problem is enough, and the fixture provider (`YOUTUBE_PROVIDER=fixture`) needs no credentials. Please allow time for a fix before publishing details.

## What the project defends against

The operator is trusted: the person who sets the environment and chooses the database, the import and archive roots and the provider credentials. Everything else is treated as hostile:

- tool arguments from any MCP or HTTP client, including an agent steered by text it read
- a remote actor holding a low-privilege bearer key
- a web page open in a browser on the same machine (cross-site requests, DNS rebinding)
- transcript, caption, comment, metadata, media content, frames, on-screen text, frame notes, provider responses and anything the downloader prints

For [remote media](docs/storage.md), trust the operator’s entire root, including DNS, server-side aliases and access policy. Validate object responses as hostile data. Keep SQLite and the private cache local. Never share prefixes across workspaces. WebDAV uses Basic authentication. A plaintext HTTP request exposes the reusable password to anyone able to observe it. Use verified HTTPS by default. Per-root HTTP opt-in exposes traffic to the private network. Use separate, least-privilege credentials and never set them in a URI. Remote delete can be delayed, and backups and previous versions can survive.

Reports in scope include: reading or writing outside `IMPORT_ROOT`, `AUDIO_ARCHIVE_ROOT`, `MEDIA_ROOT` or the media cache, a caller choosing where the worker writes or what a stored file is called, starting an audio download without the operator's `ALLOW_URL_AUDIO` switch or a video download without `ALLOW_URL_VIDEO`, one switch enabling the other, steering a download to another address or adding an argument to it, a kept download returning as a local recording, a caller raising, resetting or getting around the operator's daily download caps or the cap on stored media, a caller setting, changing or reading the operator's `URL_MEDIA_PROXY`, a download that goes out directly while that proxy is set, a remote role reaching a tool it was not granted, credentials appearing in output, logs or errors, one request or one file causing a crash or unbounded processor, memory or disk use, SQL injection, silent change or loss of stored evidence, hashes or citations, and weaknesses in the build and release pipeline.

Out of scope:

- An operator exposing the local API beyond loopback, running the remote service without a TLS proxy, or sharing one database between groups that must not see each other's data. [docs/remote.md](docs/remote.md) and [docs/deployment.md](docs/deployment.md) describe the supported setups.
- Whether a transcript is authentic or a claim is true. Evidence is unverified by design.
- Vulnerabilities in FFmpeg, yt-dlp, speech models or other software the operator installs. Keep them patched and isolate untrusted media.
- What an operator downloads after setting `ALLOW_URL_AUDIO=1` or `ALLOW_URL_VIDEO=1`, and whether that download is permitted. Both switches are off by default, each is a separate decision, and the operator answers for the platform's terms and for copyright: see [URL audio](docs/ingestion.md#url-audio-opt-in) and [URL video](docs/ingestion.md#url-video-opt-in).
- The proxy an operator names in `URL_MEDIA_PROXY`: who can reach it, what it logs and how the platform treats its address. It has no authentication here, so [limit access on the network](docs/ingestion.md#download-proxy).
- Load from an actor that stays within the request rate the operator granted it.

The controls and their limits are listed in [ARCHITECTURE.md](ARCHITECTURE.md#security-review-v12).

## Verifying a release

Each release publishes `SHA256SUMS` and a signed build provenance attestation for every asset. After downloading:

```sh
sha256sum -c SHA256SUMS --ignore-missing
gh attestation verify youtube-investigator-1.7.0-x86_64-unknown-linux-gnu.tar.gz --repo misarescu/youtube-investigator
```

The second command confirms the file was built by this repository's release workflow from the tagged commit.

# Security

Report a weakness in `crawl`, its MCP server or crawlapi itself privately to **support@crawlapi.dev**, not in a public issue. Include the version (`crawl --version`), your platform and the steps that show it. There is no paid bug bounty; with your permission we credit valid fixes on the [changelog](https://docs.crawlapi.dev/changelog).

Safe harbour, scope and the rest of the policy: https://crawlapi.dev/security#reporting-a-weakness

Only the latest release gets security fixes.

## Verify a download

Every release archive is listed in `SHA256SUMS` and carries a GitHub build attestation:

```bash
sha256sum --ignore-missing -c SHA256SUMS
gh attestation verify crawl-x86_64-unknown-linux-musl.tar.gz --repo crawlapi-dev/crawl
```

The install scripts check the SHA-256 before they unpack anything. The npm packages are published from this repository's release workflow with npm provenance.

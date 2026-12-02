# Governance

HatchZip has a single maintainer, Yash Bavadiya ([@xevrion](https://github.com/xevrion)), who makes the final decision on what is merged and released.

## How decisions are made

- Work is discussed in the open, in [issues](https://github.com/xevrion/hatchzip/issues) and pull requests.
- New formats, and any change to the journal, the batch order or truncation, start with an issue describing the approach, so the crash-safety argument is settled before code is written.
- Every pull request is reviewed against [CONTRIBUTING.md](CONTRIBUTING.md) and [AGENTS.md](AGENTS.md). A change that can lose data is not merged until it has been run for real, with the output compared byte for byte and the crash tests passing on Linux, macOS and Windows.
- When a proposal is declined, the reason is given in the issue or pull request.

## Security

Vulnerabilities are reported privately, as described in [SECURITY.md](SECURITY.md), through GitHub's private vulnerability reporting. Fixes are prepared in a private advisory and published together with the advisory and a release. Reporters are credited unless they prefer otherwise.

## Money

Sponsorship and grants are spent on the project's costs, such as code signing and an independent security review, and on the maintainer's time working on HatchZip. Sponsorship buys no say over the roadmap, priority support or the security process; [SPONSORS.md](SPONSORS.md) has the full policy.

## License

HatchZip is licensed under [MIT](LICENSE-MIT) OR [Apache-2.0](LICENSE-APACHE), at the user's option. Contributions are accepted under the same terms. The UnRAR source code used for RAR support is under its own [license](LICENSE-UNRAR).

## Becoming a reviewer

Contributors who have had several pull requests merged and know the crash-safety rules can be invited to review pull requests. Reviewers can approve changes, while merging, releases and security advisories stay with the maintainer until the project has more than one person it can trust with them. This document will be updated when that changes.

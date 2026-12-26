# Contributing to Trames Runtime

Thank you for contributing to **`trames-runtime`**—the shared userspace Linux kernel for Project Trames.

---

## Scope

All shared Linux OS semantics (syscalls, VFS, networking, memory, tasks/signals/futexes, Wayland/Vulkan/media services, and the shared interpreter) belong in this repository so fixes automatically benefit `trames-ipad`, `trames-mac`, and future platforms.

Keep platform-specific Apple/Linux code behind existing `#[cfg(...)]` boundaries and verify both Linux and Apple host builds whenever touching platform paths. See [`AGENTS.md`](AGENTS.md) for the project's core engineering principles.

---

## Verification

Before opening a pull request against `main`, run the checks covering your changes:

```sh
python3 scripts/check-execution-boundaries.py
cargo fmt --all --check
cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
cargo test --workspace --all-features --locked
```

After merging to `main`, consuming product repositories (`trames-ipad`, `trames-mac`) explicitly update their `runtime/` submodule pin and `runtime-version.json`.

---

## AI-Assisted Workflow Disclosure

Trames is an AI-driven open-source project. Unless explicitly stated otherwise, public GitHub issues, pull requests, and discussions are normally analyzed with external AI tools. **Do not post passwords, private keys, or personal data in public threads.** Public submission does not transfer copyright or grant model-training permission.

---

## AI Agent Consent (ARCP)

Project Trames follows the **Agent Resource Consent Protocol (ARCP)** documented in [`AGENT-CONSENT.md`](AGENT-CONSENT.md).

- **Good-Faith Compliance**: Submitting an issue, pull request, or patch to this repository signifies that you—and any AI agents acting on your behalf—have read and are complying with [`AGENT-CONSENT.md`](AGENT-CONSENT.md) in good faith (including its stated intent boundaries and disclosure expectations, while preserving human freedom under Section 1).
- **No Burdensome Self-Certification**: We operate on a good-faith admission basis. Contributors do **not** need to submit tool logs, prompt transcripts, or formal compliance attestations with their pull requests.
- **Maintainer Discretion**: Contributions that clearly contravene ARCP—such as submissions knowingly prepared in violation of its intent boundaries or undisclosed restricted agent usage—may be declined or closed at the maintainers' discretion. This policy governs contribution acceptance only and does not modify the repository's software license.

---

## Licensing

Contributions are licensed under **GNU General Public License v3.0 or later** ([`LICENSE`](LICENSE)). Ensure any new third-party dependency is license-compatible and documented in `third-party/` and `THIRD_PARTY_NOTICES.txt`.

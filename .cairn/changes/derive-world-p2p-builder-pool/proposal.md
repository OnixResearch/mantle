# Wave 15: Zero-Trust P2P Nix/Mantle Builder Pool

## Motivation

Static `ssh-ng://` Nix remote builders fail loudly on sleeping or NAT-bound hosts, while Potluck's ambient-root club pool explicitly warns that any peer can inject arbitrary paths into a consumer's Nix store.

## Proposal

Adapt `fzakaria/potluck`'s dynamic Nix `build-hook`, `builders-use-substitutes = true` enforcement, `built_by` cache-warmth affinity, and speed-normalized weekly-decaying credit scheduler into `crunch-nix-gateway-core` and `crunch-remote-core`, hardened by Mantle's zero-trust store admission gate (2-of-2 / N-of-M distinct-owner quorum verification, explicit trusted-fleet allowlist, or clean-sandbox replay verification, with fail-closed equivocation quarantine).

## Non-Claims

- Pure core modules do not perform network I/O, Ed25519 signature verification, or systemd cgroup enforcement; host shells remain responsible for cryptographic verification and process isolation.

# Changelog

This page is for the operator reading what a release holds before an upgrade, with one section per release starting at
the first release, 0.1.0.

## Unreleased

- The analytics routes answer `cache_write_5m`, `cache_write_1h` and `thinking` on a group's `cost`, `billed` and
  `equivalent_split`, beside the four parts, which still sum to the total.
- The unused allowance route orders the rows of one week by their observation, newest first, where the rows' resets lie
  up to a minute apart. A script that read the order as documented has nothing to change.

## 0.1.0

Initial release.

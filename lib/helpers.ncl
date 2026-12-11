# crunch stdlib: conversion helpers.
#
# Enum-to-string functions using Nickel 1.18 `std.string.from_enum` with static
# type annotations for compile-time and contract verification.

{
  system_to_string
    : [|
      'i386-linux,
      'x86_64-linux,
      'aarch64-linux,
      'x86_64-darwin,
      'aarch64-darwin,
    |] -> String
    | doc "Convert a System enum tag to its string representation."
    = std.string.from_enum,

  hash_algo_to_string
    : [| 'md5, 'sha1, 'sha256, 'sha512, 'blake3 |] -> String
    | doc "Convert a HashAlgo enum tag to its string representation."
    = std.string.from_enum,

  hash_mode_to_string
    : [| 'flat, 'recursive |] -> String
    | doc "Convert a HashMode enum tag to its string representation."
    = std.string.from_enum,

  addressing_mode_to_string
    : [| 'input-addressed, 'content-addressed |] -> String
    | doc "Convert an addressing mode enum tag to its string representation."
    = std.string.from_enum,
}

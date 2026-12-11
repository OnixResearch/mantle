# Nickel 1.18 symbolic-string & typed-ADT showcase for Mantle.
#
# Demonstrates:
#   1. Native `Derivation` closed record contract with `| optional | not_exported`
#      metadata (`pname`, `version`, `meta`, `passthru`) and late-bound
#      `name | default = "%{pname}-%{version}"` overridden cleanly via
#      `& { version = "2.0" }` (zero `overrideAttrs` boilerplate).
#   2. Multi-output helper library derivation (`outputs = ["out", "dev"]`).
#   3. Nickel 1.18 `drv-s%"..."%` symbolic strings in `builder`, `args`, and `env`
#      referencing `'Drv` and `'Output { drv = ..., output = "dev" }` inputs with
#      ZERO manual `inputs = [...]` duplication.
#   4. Typed `Source` ADT (`mantle.source.url { ... }`) lowered via
#      `fetch.from_source` into a `builtin:fetchurl` fixed-output derivation.
#
# Verify with Nickel 1.18:
#   nickel typecheck --import-path lib examples/nickel-118-symbolic.ncl
#   nickel eval --import-path lib examples/nickel-118-symbolic.ncl

let mantle = import "lib.ncl" in
let fetch = import "fetch.ncl" in

# 1. Helper tool derivation referenced via `'Drv` inside symbolic strings.
let dep = {
  pname | default = "demo-tool",
  version | default = "1.0",
  name | default = "%{pname}-%{version}",
  builder = "/bin/sh",
  args = [
    "-c",
    "mkdir -p $out/bin && printf '#!/bin/sh\\necho demo-tool\\n' > $out/bin/demo-tool && chmod +x $out/bin/demo-tool",
  ],
  addressing_mode = 'input-addressed,
  meta = { description = "Helper CLI tool used by the consumer builder" },
} | mantle.Derivation in

# 2. Multi-output helper library derivation; consumer selects only `"dev"`.
let lib_dep = {
  pname | default = "demo-lib",
  version | default = "1.0",
  name | default = "%{pname}-%{version}",
  builder = "/bin/sh",
  outputs = ["out", "dev"],
  args = [
    "-c",
    m%"
      mkdir -p $out/lib $dev/include
      printf '#define DEMO_LIB_API 1\n' > $dev/include/demo_lib.h
    "%,
  ],
  addressing_mode = 'input-addressed,
  meta = { description = "Multi-output helper library with separate dev headers" },
} | mantle.Derivation in

# 3. Typed Source ADT lowered into a `builtin:fetchurl` fixed-output derivation.
let upstream_source =
  mantle.source.url {
    url = "https://example.com/nickel-118-demo-src-2.0.tar.gz",
    hash = "sha256-Q3QXOoy+iN4VK2CflvRulYvPZXYgF0dO7FoF7CvWFTA=",
    unpack = true,
  }
in
let fetched_src = fetch.from_source upstream_source in

# 4. Base consumer derivation:
#    - Uses `| optional | not_exported` fields (`pname`, `version`, `meta`, `passthru`).
#    - Late-binds `name` so `& { version = "2.0" }` recomputes `name` automatically.
#    - Uses `drv-s%"..."%` symbolic strings in `builder`, `args`, and `env` with
#      NO manual `inputs = [...]` field; `crunch-glue` auto-registers every
#      referenced derivation and selected output.
let base_consumer = {
  pname | default = "nickel-118-demo",
  version | default = "1.0",
  name | default = "%{pname}-%{version}",
  addressing_mode = 'input-addressed,
  builder = drv-s%"%{'Drv dep}/bin/demo-tool"%,
  args = [
    drv-s%"--include=%{'Output { drv = lib_dep, output = "dev" }}/include"%,
    drv-s%"--src=%{'Drv fetched_src}"%,
  ],
  env = {
    TOOL_BIN = drv-s%"%{'Drv dep}/bin/demo-tool"%,
    LIB_DEV_HEADERS = drv-s%"%{'Output { drv = lib_dep, output = "dev" }}/include"%,
    UPSTREAM_SRC = drv-s%"%{'Drv fetched_src}"%,
  },
  meta = {
    description = "End-to-end Nickel 1.18 symbolic-string and Source ADT showcase",
    license = "MIT",
  },
  passthru = {
    source = upstream_source,
    fetched = fetched_src,
  },
} | mantle.Derivation in

# Lazy `&` override: recomputes `name` to `"nickel-118-demo-2.0"` while
# `pname`, `version`, `meta`, and `passthru` stay `not_exported`.
base_consumer & { version = "2.0" }

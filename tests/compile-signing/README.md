# Signing a compiled program

`run.mjs` compiles one program in each shape: a single executable, one that unpacks its Node, and `--smol`. It signs each with the tool of the system it runs on, asks that system whether the signature is good, starts the program, and asks again. A copy with one byte changed has to be found broken.

| System | Signed with | Identity |
| --- | --- | --- |
| macOS | `codesign`, hardened runtime, `node.entitlements` | ad hoc |
| Windows | `Set-AuthenticodeSignature` | a certificate made for the run, in no store |

On macOS it also asks before signing, because the compiler signs what it writes there.

`node.entitlements` has the two that Node needs for the code it compiles while it runs: `allow-jit` on arm64, `allow-unsigned-executable-memory` on Intel, where V8 doesn't ask for its memory with `MAP_JIT`. Hosted runners have System Integrity Protection off and run a program without them too, so this test can't notice a missing one.

```sh
NUB=target/release/nub __NUB_LAUNCHER_TEMPLATE=crates/nub-launcher/target/release/nub-launcher \
  node tests/compile-signing/run.mjs 26.15.1
```

It runs in the `compile-native` workflow on macOS and Windows. It downloads a Node, so it refuses to run anywhere else than in CI or on a builder.

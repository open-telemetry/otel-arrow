# Formal models

Executable models of engine and node protocols live in
[`formal/`](../formal), one directory per model, written in
[Quint](https://quint-lang.org/). Each model directory has a `README.md`
that says what the model covers and a `check.sh` that runs all of its
checks and fails on an unexpected result.

## Setup

- Quint 0.33 or later: `npm i -g @informalsystems/quint`. The first run
  downloads the Rust evaluator and Apalache into `~/.quint`.
- Java 17 or later for `quint verify`.

Tested with Quint 0.33.1 and Apalache 0.62.4.

## Running

From a model's directory, `./check.sh` runs everything. Single checks:

```sh
# deterministic scenarios
quint test <tests>.qnt --main=<module>
# random simulation
quint run <model>.qnt --main=<instance> --invariant=<name> \
  --max-samples=5000 --max-steps=25
# exhaustive search with TLC
quint verify <model>.qnt --main=<instance> --invariant=<name> --backend=tlc
```

`quint verify` without `--backend` uses Apalache instead of TLC.

## Tips

- `quint verify --backend=tlc` turns off TLC's deadlock check. To catch a
  deadlock, enable the stutter step only in final states and check that
  simulated traces always reach `--max-steps`.
- Nearby `--seed` values explore almost the same traces. To re-run a
  simulation on another seed, space the seeds further apart than
  `--max-samples`.
- `quint verify` writes its output to `_apalache-out/`; add it to the
  model's `.gitignore`.

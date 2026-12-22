# Archived register states

Starting points for recipes with a `[state]` section (`recipes/30_*`, `recipes/31_*`; format and
semantics in `hex-prog/src/state.rs`). A program that has one starts from these registers, in the
privilege mode the archive names, instead of from seed-derived values; the seed picks which archive.

| file | from | mode |
|------|------|------|
| `scalar_supervisor.toml` | recipe 16, seed 7, iteration 0 | supervisor |
| `scalar_user.toml` | recipe 16, seed 7, iteration 1 | user |
| `hvx_guest.toml` | recipe 17, seed 7, iteration 0 (with vectors) | guest |
| `hvx_user.toml` | recipe 17, seed 7, iteration 1 (with vectors) | user |

Archive a state from any run that used the direct driver (its iteration directory has
`ref_output.txt` when the iteration failed or with `--keep-passing`):

    hex-verif --extract-state results/iter_3/ref_output.txt --state-mode user \
        --state-description "what it is" --state-out states/mine.toml

`--state-checkpoint N` picks the checkpoint (default 0). The mode is not part of what the programs
dump, so choose it when archiving, or override it for a whole recipe with `[state] mode = "..."`.

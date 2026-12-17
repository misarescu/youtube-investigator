# Raw YouTube panel fixtures

These fictional clipboard samples exercise the [Rust parser](../../../src/parsers.rs). Never cite them. Compare each `*.txt` input with its reviewed `*.expected.json` segments using `cargo test --locked --offline --test rust_integration raw_panel`.

- `glued_singular_s.txt` covers singular spoken labels followed by a cue starting with `s` or `S`. It also covers plural labels, standalone label lines and a language tag.
- `glued_singular_short.txt` covers the same boundary in a three-cue transcript.

Add only synthetic inputs. Review expected text and timestamps independently of parser output.

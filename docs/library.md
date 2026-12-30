# Using UAT as a Rust library

UAT is both a Rust library and the `uat` command-line binary. Embedders can depend
on `uat` with `default-features = false` to pull in only the subsystems they
need; builds that omit `retrieval` never link `libzvec_c_api`.

> Work in progress on the local integration branch; the embedded API examples in
> this file are completed together with the library builders.

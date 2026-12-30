# Reference

Exhaustive listings. Use these to look something up — every flag,
every key, every operator.

- **[CLI](cli/index.md)** — every subcommand, every flag, every default.
- **[Configuration](configuration.md)** — every `fermut.toml` key
  with type, default, and effect.
- **[Operators](operators/index.md)** — full mutation catalogue (30
  stable + 8 experimental + 3 parity + 5 profile-gated) with examples.
- **[Environment variables](environment-variables.md)** — every var
  fermut reads from the process environment.
- **[Shell completion](shell-completion/index.md)** — install
  completions for bash / zsh / fish / powershell / elvish.
- **[Troubleshooting](troubleshooting/index.md)** — the symptoms we
  see most often and how to fix them.
- **[Internals](internals/index.md)** — code-level tour, crate map,
  data flow per `fermut run`. Includes
  **[adding an operator](internals/adding-operators.md)** for
  contributor onboarding.
- **[Benchmarks](benchmarks.md)** — wall-clock comparison vs
  mutmut, cosmic-ray, poodle; methodology + reproduction.
- **[Parity](parity.md)** — detection parity vs mutmut: catalogue
  coverage (~99% of mutmut's mutation lines) and detection-loss on the
  mutations both tools run (5 of 3,019, 3 reproduced), across four repos. Methodology + reproduction.
- **[Papers](papers.md)** — the research the docs cite, and how to cite
  fermut.
- **[Policies](policies/index.md)** — versioning, MSRV, supported
  Python, distribution channels, security.
- **[License](license.md)** — MIT OR Apache-2.0.

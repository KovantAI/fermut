---
description: Explain one surviving mutant and decide - write a test, or record it as equivalent
argument-hint: <mutant key or id>
---

Triage the fermut mutant `$ARGUMENTS`.

Keep the single quotes around the key in every command: keys contain `>` and
`<`, which the shell would treat as redirects. If the key itself holds a single
quote, write that quote as `'\''`.

1. `fermut explain '$ARGUMENTS'` shows the source, the mutation and the tests
   that cover the line.
2. Decide whether a test can tell the mutant apart from the original.
   - If yes: write that test, then confirm with
     `fermut run <file> --mutant '$ARGUMENTS'` that the mutant is `killed`.
   - If no (it changes nothing observable): explain why in one or two
     sentences, and propose the ledger entry for the user to run:
     `fermut ledger add '$ARGUMENTS' --kind equivalent --reason "<why>"`.
     Don't run it yourself; the user approves equivalents.

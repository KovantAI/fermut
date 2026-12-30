# Papers

The published work fermut's docs and design rest on, and what each paper is
cited for. To cite fermut itself, use
[`CITATION.cff`](https://github.com/KovantAI/fermut/blob/main/CITATION.cff)
(GitHub's **Cite this repository** button reads it) and give the version you ran.

## Equivalent mutants

Used in [How much noise to expect](../getting-started/evaluating.md#how-much-noise-to-expect).

- S. Alimadadi, G. Gharachorlu. *Hybrid Fault-Driven Mutation Testing for
  Python.* ICSE 2026.
  [doi:10.1145/3744916.3787804](https://doi.org/10.1145/3744916.3787804),
  [arXiv:2601.19088](https://arxiv.org/abs/2601.19088).
  PyTation: 1.61% equivalent mutants on average per project, 0–4.74%. Also our
  source for Cosmic Ray's 5.7%, which it quotes from the next paper.
- L. Guerino, P. H. Kuroishi, A. Paiva, A. Vincenzi. *Static and Dynamic
  Comparison of Mutation Testing Tools for Python.* SBQS 2024.
  [doi:10.1145/3701625.3701659](https://doi.org/10.1145/3701625.3701659).
- M. Kintis, M. Papadakis, Y. Jia, N. Malevris, Y. Le Traon, M. Harman.
  *Detecting Trivial Mutant Equivalences via Compiler Optimisations.* IEEE TSE
  44(4), 2018.
  [doi:10.1109/TSE.2017.2684805](https://doi.org/10.1109/TSE.2017.2684805).
  Comparing compiled code finds 7.4% of C and 5.7% of Java mutants equivalent.
  On hand-checked mutants that method found about 30% (C) and 54% (Java) of the
  equivalent ones, so the full rates are higher.
- D. Schuler, A. Zeller. *Covering and Uncovering Equivalent Mutants.* STVR
  23(5), 2013. [doi:10.1002/stvr.1473](https://doi.org/10.1002/stvr.1473).
  About 45% of undetected mutants were equivalent, in 140 hand-classified
  mutations of seven Java programs.

## Minimal operator sets

Used in [Operator profiles](operators/profiles.md#why-minimal).

- G. Kaminski, P. Ammann, J. Offutt. *Better Predicate Testing.* AST 2011.
  [doi:10.1145/1982595.1982608](https://doi.org/10.1145/1982595.1982608).
  Three of the seven relational-operator mutants are enough. Extended in
  *Improving Logic-Based Testing*, JSS 86(8), 2013,
  [doi:10.1016/j.jss.2012.08.024](https://doi.org/10.1016/j.jss.2012.08.024).
- R. Just, G. M. Kapfhammer, F. Schweiggert. *Do Redundant Mutants Affect the
  Effectiveness and Efficiency of Mutation Analysis?* ICST 2012.
  [doi:10.1109/ICST.2012.162](https://doi.org/10.1109/ICST.2012.162).
  The sufficient replacements for `&&` and `||`. It lists four per operator;
  fermut makes three.

## Subsumption and dominator score

Used in [`fermut subsume`](cli/subsume.md#what-it-computes).

- P. Ammann, M. E. Delamaro, J. Offutt. *Establishing Theoretical Minimal Sets
  of Mutants.* ICST 2014.
  [doi:10.1109/ICST.2014.13](https://doi.org/10.1109/ICST.2014.13).
  Redundant mutants can inflate the score; how to minimize a mutant set for a
  given test set.
- B. Kurtz, P. Ammann, M. E. Delamaro, J. Offutt, L. Deng. *Mutant Subsumption
  Graphs.* ICSTW 2014.
  [doi:10.1109/ICSTW.2014.20](https://doi.org/10.1109/ICSTW.2014.20).
  True subsumption can't be computed; dynamic subsumption approximates it from
  a test set.
- B. Kurtz, P. Ammann, J. Offutt, M. E. Delamaro, M. Kurtz, N. Gökçe.
  *Analyzing the Validity of Selective Mutation with Dominator Mutants.* FSE
  2016. [doi:10.1145/2950290.2950322](https://doi.org/10.1145/2950290.2950322).
  Scores test sets by dominator mutants.

## Higher-order mutants

Used in [`fermut hom`](cli/hom.md).

- Y. Jia, M. Harman. *Higher Order Mutation Testing.* Information and Software
  Technology 51(10), 2009.
  [doi:10.1016/j.infsof.2009.04.016](https://doi.org/10.1016/j.infsof.2009.04.016).
  Defines strongly subsuming higher-order mutants.
- J. P. Diniz, C.-P. Wong, C. Kästner, E. Figueiredo. *Dissecting Strongly
  Subsuming Second-Order Mutants.* ICST 2021.
  [doi:10.1109/ICST49551.2021.00028](https://doi.org/10.1109/ICST49551.2021.00028).
  Estimates they could cut the mutants to run by about 22.3%.

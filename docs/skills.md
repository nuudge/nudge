# Skills

Package reusable expertise as a folder: a `SKILL.md` (YAML frontmatter with `name` +
`description`, then markdown instructions) plus optional reference files and scripts.

Drop skills under `~/.nudge/skills/<name>/` (personal; `$NUDGE_HOME/skills` if set) or
`.nudge/skills/<name>/` in the working directory (project, which wins on a name collision;
parent directories aren't searched); they're discovered at startup.

Only each skill's name and description sit in context until the model decides one fits the
task and loads its full instructions on demand (via a `use_skill` tool) — so you can install
many skills with negligible context cost. The instructions can point at bundled files the
model reads with `Read` and scripts it runs with `Bash`.

## Rules

A skill's `name` is 1–64 lowercase letters, digits and hyphens, and `anthropic` and
`claude` are reserved; its `description` is non-empty and at most 1024 characters. The
frontmatter `name`, not the folder name, identifies the skill. A skill that breaks a rule
is skipped and the error reported at startup. The skill list is fixed at startup, so
restart nudge after adding or changing one. `use_skill` needs no permission; a script it
points at still asks when run through `Bash`.

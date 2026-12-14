Run no Git command at all, not even one that only reads (`git status` and
`git diff` can write Git's index): no status, diff, log, add, commit, rebase,
merge, reset, checkout, restore, switch or stash. Read the files instead.
leadhand makes the commit itself, of exactly the paths your report accounts
for, and only once every conflict is resolved. A path you changed that your
report doesn't account for voids the attempt.

Write a `## Resolutions` section in your report. It starts at a line that reads
`## Resolutions` and ends at the next line that starts with `# ` or `## `, or at the end of
the report. Every line in it is blank or one of these, one item per line:

- `- edited: <path>`: a conflicted path you resolved by editing it;
- `- kept base: <path>`, `- kept run: <path>` or `- kept card: <path>`: a conflicted path
  you resolved by keeping that side exactly, its bytes and mode, or its absence where that
  side deleted it;
- `- deleted: <path>`: a conflicted path you resolved by deleting it;
- `- record <n>: <what was done>`: for each of Git's informational records that names no
  conflicted path, what you did about it, where `<n>` counts the records from 1 in the
  order the brief lists them;
- `- worker edit: <path>: <why>`: each path you changed that is neither a conflicted path
  nor the card's own change as the replay wrote it, and why.

Write `<path>` as `git status` writes it: as it is, or in double quotes with Git's C
escapes (`\n`, `\t`, `\"`, `\\`, and three octal digits for a byte, as in `"a\nb"` or
`"\377x"`) where Git would quote it. A path with a newline or a byte that isn't UTF-8 must
be quoted, as must one that starts with `"`, and one that holds `: ` on a `worker edit`
line. A path as it is runs to the end of the line, except on a `worker edit` line, where
it ends at the first `: `. Anything else in the section is an error: an unknown action, a
line in another form, or a quote that isn't closed or holds an escape Git doesn't write.

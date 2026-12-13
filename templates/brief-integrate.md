# Brief: integrate the card with the run branch

The run branch moved since this card was cut, and the card's change conflicts
with it. leadhand has put the card branch at the run tip and written the merge
of the two into the checkout, once, uncommitted: every path the card changed is
there, and each conflicting path is as Git's merge left it (a text file with
conflict markers labelled with the two commits' IDs, a binary file with the run
tip's bytes).

- Run tip: $run_tip
- The card's intent: $card_intent
- The run branch's intent: $run_intent

Conflicting paths, each with the files that hold its sides (read them, never
edit them):

$conflicts

Git's records of the merge, numbered as your `record <n>` lines name them:

$records

Resolve each conflict in the checkout so that both sides' intent holds. Resolve
only what the conflicts need, inside the allowed paths, and leave every other
path the card changed as it is. Then run the tests again and write your report
to the report file.

Run no Git command that changes anything: no rebase, merge, commit, add, reset,
checkout, restore, switch or stash. leadhand makes the commit itself, of
exactly the paths your report accounts for, and only once every conflict is
resolved. A path you changed that your report doesn't account for voids the
attempt.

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

An untouched binary conflict holds the run tip's bytes: say `kept run` to keep
them. At a path where a side is a gitlink (a submodule's commit), only
`kept run` can be taken: leadhand never stages a gitlink.

$context

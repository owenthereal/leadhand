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

$resolutions

An untouched binary conflict holds the run tip's bytes: say `kept run` to keep
them. At a path where a side is a gitlink (a submodule's commit), only
`kept run` can be taken: leadhand never stages a gitlink.

$context

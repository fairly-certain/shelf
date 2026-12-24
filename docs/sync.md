# Sync between your own machines

Shelf sends clips directly from one machine to the other, encrypted, with no account or server.

## Pairing needs a person

1. On each machine run `shelf sync ticket`, and give that ticket to the other machine with `shelf sync pair <ticket>`. This only makes a request. Nothing is sent or accepted yet.
2. Approve the request on each machine. In the app, compare the code with the one on the other screen. On a machine with no window, run `shelf sync approve` in a terminal and type the code the other machine shows. `shelf sync pending` and `shelf sync peers` show codes.

Clips flow once both machines have approved. `shelf sync unpair <endpoint_id>` ends it. Pairing again after that needs approval again. Requests and decisions are listed by `shelf audit`.

**What this protects against.** It stops an agent that uses Shelf's own commands from quietly adding a machine: `pair` cannot approve, and `approve` refuses to run without a terminal. It does not stop a program that edits Shelf's database, or one that drives a terminal the way a person would. Anything running as you can do both.

## What crosses

- Text, and anything up to 1 MiB, crosses by itself.
- Larger clips and copied files cross as a name, size and thumbnail. The content is fetched when you ask for it, or with `shelf sync fetch <item-id>`. An interrupted fetch continues where it stopped.
- A copied file is fetched from where it was copied. If it has since been moved, deleted or edited, Shelf says so and sends nothing. Folders can't be fetched yet.
- A machine can only ask for a file you copied, by clip. It cannot name a path. Files that an agent put into Shelf are not sent.
- Deleting a clip deletes it on both machines, along with any file fetched for it.
- Starring a clip and copying the same thing again cross too, so both machines show the same clips in the same order.
- There is a ceiling on what arrives without being asked for: 128 MiB of text for one clip, and 1 GiB in one go. Text over the first waits until you open the clip. Anything over the second comes in the next pass, a few seconds later.
- A wrong clock never stops sync, and never brings back a deleted clip. While the clocks are less than ten minutes apart, both machines show the same order. Beyond that, a clip from the machine that runs ahead is placed at the moment it arrives, so a few clips may sit in a different order.

Both machines need the same version of Shelf. If they differ, sync stops and `shelf sync status` says which machine to look at.

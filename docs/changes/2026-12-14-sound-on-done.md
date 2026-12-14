---
decision: The console plays one short chime when a turn ends, watched or not, and `console.sound: false` silences it | a turn ending is the one moment a terminal cannot show you, OpenCode's desktop answers it with a per-event sound, and an embedded WAV handed to the platform's own player costs one small module where a terminal bell costs the voice we cannot choose | set `console.sound` to false, or delete `crates/console/src/sound.rs` and the call beside the status update
raise: crate cli +6, crate console +87, crate types +1, comments +3, tests +40
ledger=: finished-turn ping | 17.4 | core | M | S | the console plays one short embedded chime when a session's status leaves working, watched or not, through afplay, pw-play, paplay or aplay with the previous clip cut, silent under --headless and when `console.sound` is false, while the OSC 9 and OSC 99 notifications keep their one-second away delay
---
The console now says a turn finished out loud. `crates/console/src/sound.rs` carries one embedded WAV and hands it to the first player that will start on this machine, in the order `afplay`, `pw-play`, `paplay`, `aplay`, cutting whatever the last ping left playing. The file is written once to the temporary directory and reused, so an installed Yi needs nothing beside it and the 13 KB travels inside the binary.

It fires where the session's status leaves `Working`, which is the moment the agent stops and control is back, whether the pane that ran it is the one being watched or not. The OSC 9 and kitty OSC 99 notifications keep their own path, a second of holding on the away queue, so a banner still means nobody was looking and a chime no longer depends on that.

It is silent when the run is headless, and silent when `console.sound` is false, which is the one new key and the only way to turn it off.

The chime is Yi's own, measured against the OpenCode clip it was chosen from: two knocks, the first at 45 ms and the second at 125 ms, centroid 1960 Hz against 2052, peak matched.

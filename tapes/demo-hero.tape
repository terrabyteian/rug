Output docs/demo-hero.gif
Output target/demos/demo-hero.mp4

Set Shell "zsh"
Set FontSize 20
Set Width 1540
Set Height 830
Set Padding 24
Set Theme "Dracula"
Set Framerate 24
Set TypingSpeed 40ms

# Hidden setup: launch from the staged demo tree, select everything, then
# unmark the modules that can't plan here (remote-state/demo needs MinIO,
# big-state has no sources by design) and the two deliberately slow ones,
# then return the cursor to the top. The recording opens on the Select
# screen with the tree already marked.
Hide
Type `alias rug="$PWD/target/release/rug"; cd /tmp/acme/infra; clear`
Enter
Type "rug"
Enter
Sleep 2s
Type "*"
Sleep 200ms
Type "jjjjjjjjjjjjjj"
Sleep 200ms
Space
Sleep 100ms
Type "jjj"
Sleep 100ms
Space
Sleep 100ms
Type "jj"
Sleep 100ms
Space
Sleep 100ms
Type "j"
Sleep 100ms
Space
Sleep 100ms
Type "g"
Sleep 300ms
Show

# The whole tree is marked — kick off plans across all of it
Sleep 1.2s
Type "p"

# Run screen: 4 tasks at a time cascade through 18 modules
Wait+Screen@60s /✓18/
Sleep 2.5s

# Back on Select: every module now carries a cached-plan badge
Escape
Sleep 3s

Hide
Type "q"
Type "q"

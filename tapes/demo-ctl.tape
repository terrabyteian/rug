Output docs/demo-ctl.gif
Output target/demos/demo-ctl.mp4

Set Shell "zsh"
Set FontSize 17
Set Width 1540
Set Height 830
Set Padding 24
Set Theme "Dracula"
Set Framerate 24
Set TypingSpeed 40ms

# Hidden setup: a shell on the left, and on the right a rug where the user
# has already planned the two apps
Hide
Type "tapes/agent-stage.sh shell"
Enter
Wait+Screen@30s /apps/
Type "PS1='$ '; clear"
Enter
Ctrl+B
Type "o"
Sleep 300ms
Type "/"
Sleep 200ms
Type "apps"
Enter
Sleep 200ms
Type "*"
Sleep 200ms
Type "p"
Wait+Screen@30s /done/
Sleep 500ms
Ctrl+B
Type "o"
Sleep 300ms
Show

# A module rug ctl plans joins the board as a guest row, marked +
Sleep 1.5s
Type "rug ctl plan platform/dns --show --wait"
Sleep 300ms
Enter
Sleep 4s

# Plans the user made are theirs: refused without --replace
Type "rug ctl plan apps/api"
Sleep 300ms
Enter
Sleep 3s

# A destroy only asks
Type "rug ctl destroy platform/dns --wait"
Sleep 300ms
Enter
Wait+Screen@30s /1 request/
Sleep 2.5s

# The user opens the request and declines it
Ctrl+B
Type "o"
Sleep 800ms
Type "o"
Sleep 3s
Type "n"
Sleep 2s
Ctrl+B
Type "o"
Sleep 500ms
Type "echo $?"
Enter
Sleep 3s

Hide

Output docs/demo-agent.gif
Output target/demos/demo-agent.mp4

# A real Claude Code session, so no two takes are the same: watch the result
# before you commit it. Needs tmux, and claude on PATH and signed in.

Set Shell "zsh"
Set FontSize 17
Set Width 1540
Set Height 830
Set Padding 24
Set Theme "Dracula"
Set Framerate 24
Set TypingSpeed 40ms

# Hidden setup: Claude Code alone in tmux, with the skill from
# `rug skill install`. Down, Enter accepts the trust prompt of a new folder
# and does nothing if there is none.
Hide
Type "tapes/agent-stage.sh claude"
Enter
Wait+Screen@60s /(trust this folder|auto mode)/
Sleep 1s
Down
Enter
Wait+Screen@30s /auto mode/
Sleep 2s
Show

# The agent opens rug beside itself, plans on that board, and reports
Sleep 500ms
Type "open rug and plan the networking modules"
Sleep 500ms
Enter
Wait+Screen@120s /done \d+:\d\d/
Sleep 4s

# Asking to apply only makes a request: rug's header says one is waiting
Type "apply the first one"
Sleep 500ms
Enter
Wait+Screen@90s /1 request/
Sleep 3s

# You go to rug, open the request, read what it would change, and approve it
Ctrl+B
Type "o"
Sleep 1s
Type "o"
Sleep 3.5s
Type "y"
Wait+Screen@30s /Apply complete/
Sleep 7s

Hide
Type "q"

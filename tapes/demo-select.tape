Output docs/demo-select.gif
Output target/demos/demo-select.mp4

Set Shell "zsh"
Set FontSize 20
Set Width 1540
Set Height 830
Set Padding 24
Set Theme "Dracula"
Set Framerate 24
Set TypingSpeed 40ms

# Hidden setup + launch
Hide
Type `alias rug="$PWD/target/release/rug"; cd /tmp/acme/infra; clear`
Enter
Type "rug"
Enter
Sleep 2s
Show

Sleep 1s

# Filter: the list narrows live as you type
Type "/"
Sleep 500ms
Type@250ms "apps"
Sleep 1s

# Enter keeps the filter applied
Enter
Sleep 600ms

# Mark both filtered modules
Space
Sleep 400ms
Type "j"
Sleep 300ms
Space
Sleep 800ms

# Esc clears the filter — the full list returns, marks persist
Escape
Sleep 1.5s

# Fold the tree by depth with [ and ]
Type "["
Sleep 900ms
Type "["
Sleep 1.2s
Type "]"
Sleep 900ms
Type "]"
Sleep 1.2s

# Select everything visible
Type "*"
Sleep 2.5s

Hide
Type "q"
Type "q"

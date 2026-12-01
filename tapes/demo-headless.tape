Output docs/demo-headless.gif
Output target/demos/demo-headless.mp4

Set Shell "zsh"
Set FontSize 20
Set Width 1540
Set Height 830
Set Padding 24
Set Theme "Dracula"
Set Framerate 24
Set TypingSpeed 50ms

# Hidden setup: alias so the visible command is just `rug`
Hide
Type `alias rug="$PWD/target/release/rug"; cd /tmp/acme/infra; clear`
Enter
Show

# List the discovered modules
Type "rug list"
Enter
Sleep 3s

# Plan a subtree headlessly — output streams with a per-module prefix
Type "rug plan --filter platform"
Enter
Sleep 14s

# Exit code for CI
Type "echo $?"
Enter
Sleep 2.5s

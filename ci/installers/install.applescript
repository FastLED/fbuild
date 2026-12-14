set installerPath to POSIX path of (path to resource "install.sh")
set promptText to "Install fbuild and fbuild-daemon in ~/.local/bin? Existing versions there will be replaced."
set answer to display dialog promptText buttons {"Cancel", "Install only", "Install and add to PATH"} default button 3 cancel button 1 with title "Install fbuild"
set mode to "install"
if button returned of answer is "Install and add to PATH" then set mode to "path"
set resultText to do shell script "/bin/bash " & quoted form of installerPath & " " & mode
display dialog resultText buttons {"Done"} default button 1 with title "fbuild installed"

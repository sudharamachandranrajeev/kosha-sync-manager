Kosha - portable version

Run kosha-app.exe. Nothing is installed. kosha.exe is the command-line tool.

Your settings and index are kept in your Windows profile, not in this
folder, so replacing these files does not touch them.

This version cannot update itself. When Kosha tells you a new version is
out, download the new portable zip from the release page and replace the
files in this folder with the new ones.

Windows may warn that the program is from an unknown publisher: choose
More info, then Run anyway. To check the download, compare
  certutil -hashfile Kosha_<version>_x64_portable.zip SHA256
with the line in SHA256SUMS.txt on the release page.

Needs Windows 10 or 11 (with the WebView2 runtime, included in both).

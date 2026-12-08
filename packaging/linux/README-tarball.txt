Kosha - Linux tarball

  kosha-app   the app (tray, folders, settings)
  kosha       the command-line tool

To install for yourself only:
  install -Dm755 kosha-app kosha -t ~/.local/bin/
  install -Dm644 kosha.desktop -t ~/.local/share/applications/
  install -Dm644 kosha.png ~/.local/share/icons/hicolor/128x128/apps/kosha.png

Needs WebKitGTK 4.1, GTK 3 and libayatana-appindicator (most desktops have
them). This copy does not update itself: Kosha tells you when a new version
is out, and you replace the two programs.

If the window stays blank, start it with WEBKIT_DISABLE_DMABUF_RENDERER=1.

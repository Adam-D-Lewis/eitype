# Pieces shared by the KDE and GNOME VMs.
{ pkgs, desktop }:
let
  py = pkgs.python3.withPackages (p: [ p.pyqt6 ]);
in
{
  # eitype built from this checkout, installed under a given command name.
  eitype = pkgs.rustPlatform.buildRustPackage {
    pname = "eitype";
    version = "checkout";
    src = pkgs.lib.cleanSourceWith {
      src = ../.;
      filter = p: t: !(builtins.elem (baseNameOf p) [ ".git" "target" "vm-tests" ]);
    };
    cargoLock.lockFile = ../Cargo.lock;
    nativeBuildInputs = [ pkgs.pkg-config ];
    buildInputs = [ pkgs.libxkbcommon ];
    doCheck = false;
  };
  # A text window that writes what it receives to /tmp/sink.txt.
  sink = pkgs.writeShellScriptBin "sink" ''
    export QT_PLUGIN_PATH=${pkgs.qt6.qtwayland}/lib/qt-6/plugins:${pkgs.qt6.qtbase}/lib/qt-6/plugins
    export QT_QPA_PLATFORM=wayland
    exec ${py}/bin/python ${./sink.py}
  '';
  # Run a command as alice inside the graphical session.
  asuser = pkgs.writeShellScriptBin "asuser" ''
    exec ${pkgs.util-linux}/bin/runuser -u alice -- env HOME=/home/alice XDG_RUNTIME_DIR=/run/user/1000 \
      DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/1000/bus WAYLAND_DISPLAY=wayland-0 \
      XDG_CURRENT_DESKTOP=${desktop} XDG_SESSION_TYPE=wayland "$@"
  '';
}

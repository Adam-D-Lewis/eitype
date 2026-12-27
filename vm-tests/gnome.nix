{ nixpkgs ? <nixpkgs> }:
let
  pkgs = import nixpkgs { system = "x86_64-linux"; };
  common = import ./common.nix { inherit pkgs; desktop = "GNOME"; };
in
pkgs.testers.runNixOSTest {
  name = "eitype-gnome";
  nodes.machine = { ... }: {
    imports = [ (nixpkgs + "/nixos/tests/common/user-account.nix") ];
    virtualisation = { memorySize = 4096; cores = 4; diskSize = 4096;
      qemu.options = [ "-vga none" "-device virtio-gpu-pci" ]; };
    services.desktopManager.gnome.enable = true;
    services.displayManager.gdm.enable = true;
    services.displayManager.autoLogin = { enable = true; user = "alice"; };
    environment.gnome.excludePackages = [ pkgs.gnome-tour ];
    services.gnome.gnome-initial-setup.enable = false;
    environment.systemPackages = [ common.eitype common.sink common.asuser pkgs.glib pkgs.dbus ];
    # Allow org.gnome.Shell.Eval, which the script uses to wait for startup.
    systemd.user.services."org.gnome.Shell@".serviceConfig.ExecStart = [ "" "${pkgs.gnome-shell}/bin/gnome-shell --unsafe-mode" ];
  };
  testScript = builtins.readFile ./gnome_long_text.py;
}

{ nixpkgs ? <nixpkgs> }:
let
  pkgs = import nixpkgs { system = "x86_64-linux"; };
  common = import ./common.nix { inherit pkgs; desktop = "KDE"; };
in
pkgs.testers.runNixOSTest {
  name = "eitype-kde";
  nodes.machine = { ... }: {
    imports = [ (nixpkgs + "/nixos/tests/common/user-account.nix") ];
    virtualisation = { memorySize = 4096; cores = 4; diskSize = 4096;
      qemu.options = [ "-vga none" "-device virtio-gpu-pci" ]; };
    services.desktopManager.plasma6.enable = true;
    services.displayManager.plasma-login-manager.enable = true;
    services.displayManager.defaultSession = "plasma";
    services.displayManager.autoLogin = { enable = true; user = "alice"; };
    environment.etc."xdg/kxkbrc".text = ''
      [Layout]
      Use=true
      LayoutList=us,de
    '';
    environment.systemPackages = [ common.eitype common.sink common.asuser pkgs.dbus pkgs.glib ];
  };
  testScript = builtins.readFile ./kde_stream.py;
}

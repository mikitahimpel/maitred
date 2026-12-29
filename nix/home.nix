# home-manager module: the maitred command, its config, a shim for each command that should
# wait for a slot, and the daemon as a launchd agent.
{ self }:
{ config, lib, pkgs, ... }:
let
  cfg = config.maitred;
  toml = pkgs.formats.toml { };
  package = self.packages.${pkgs.stdenv.hostPlatform.system}.default;
  shims = lib.concatMap (lock: lock.shims or [ ]) (lib.attrValues cfg.settings.locks);
  configFile = toml.generate "maitred.toml" cfg.settings;
  shimLink = command: lib.nameValuePair ".local/bin/${command}" {
    source = lib.getExe package;
  };
in
{
  options.maitred = {
    enable = lib.mkEnableOption "maitred, locks for agents' simulators and builds";
    settings = lib.mkOption {
      type = toml.type;
      default = { };
      description = "~/.config/maitred/config.toml; see config.example.toml in the repo.";
    };
  };

  config = lib.mkIf cfg.enable {
    # The same defaults as config.example.toml; each one can be overridden.
    maitred.settings = {
      defaults.block_at = lib.mkDefault "warn";
      locks.xcodebuild = {
        capacity = lib.mkDefault 2;
        memory_gb = lib.mkDefault 6;
        cpu_cores = lib.mkDefault 6;
        group = lib.mkDefault "heavy";
        shims = lib.mkDefault [ "xcodebuild" ];
      };
      locks.ios-sim = {
        capacity = lib.mkDefault 3;
        memory_gb = lib.mkDefault 3;
        cpu_cores = lib.mkDefault 1;
        warmup_seconds = lib.mkDefault 60;
        starts_at_once = lib.mkDefault 1;
        priority = lib.mkDefault 1;
        idle_release_minutes = lib.mkDefault 45;
        group = lib.mkDefault "heavy";
        plugin = lib.mkDefault "maitred-ios-sim";
        reconcile = lib.mkDefault false;
        hand_over = lib.mkDefault true;
      };
      groups.heavy.capacity = lib.mkDefault 4;
      hook = lib.mkDefault [
        {
          pattern = ''\bsimctl\s+(boot|bootstatus|clone|create)\b|\bagent-device\s+(open|boot)\b'';
          lock = "ios-sim";
          mode = "require";
        }
        {
          pattern = ''\bsimctl\b|\bagent-device\b|\bxcodebuild\b.*-destination'';
          lock = "ios-sim";
          mode = "touch";
        }
      ];
    };

    home.packages = [ package ];
    xdg.configFile."maitred/config.toml".source = configFile;
    home.file = lib.listToAttrs (map shimLink shims);

    launchd.agents.maitred = {
      enable = true;
      config = {
        ProgramArguments = [ (lib.getExe package) "daemon" ];
        RunAtLoad = true;
        KeepAlive = true;
        ProcessType = "Interactive";
        # The daemon reads its config once. Naming the file here changes the agent whenever
        # the config does, so a switch restarts the daemon (held slots are forgotten).
        EnvironmentVariables.MAITRED_CONFIG = "${configFile}";
        StandardOutPath = "${config.home.homeDirectory}/Library/Logs/maitred.log";
        StandardErrorPath = "${config.home.homeDirectory}/Library/Logs/maitred.log";
      };
    };
  };
}

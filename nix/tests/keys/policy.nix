# Lets the TPM open `/var` in a test, with a key everybody knows. A release is
# signed by `nix/sign.nix` instead.
{
  boot.uki.settings."PCRSignature:setup" = {
    PCRPrivateKey = "${./pcr.key}";
    PCRPublicKey = "${./pcr.pub}";
    Phases = "enter-initrd:leave-initrd";
  };
}

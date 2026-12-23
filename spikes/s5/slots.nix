# The partitions of a server. Files are matched to partitions by type and in
# order, so slot A of the image is the first of each type.
rec {
  store = "1G";
  verity = "32M";
  fixed = size: { SizeMinBytes = size; SizeMaxBytes = size; };
  slotB = {
    "30-store-verity-b" = { Type = "usr-x86-64-verity"; Label = "_empty"; } // fixed verity;
    "40-store-b" = { Type = "usr-x86-64"; Label = "_empty"; } // fixed store;
  };
  state = { Type = "var"; Label = "state"; Format = "ext4"; SizeMinBytes = "512M"; };
  # A disk that holds the image already.
  onServer = {
    "00-esp" = { Type = "esp"; };
    "10-store-verity-a" = { Type = "usr-x86-64-verity"; } // fixed verity;
    "20-store-a" = { Type = "usr-x86-64"; } // fixed store;
  } // slotB;
  # An empty disk, filled from the running system.
  install = {
    "00-esp" = { Type = "esp"; Format = "vfat"; Label = "esp"; CopyFiles = "/boot:/"; } // fixed "256M";
    "10-store-verity-a" = { Type = "usr-x86-64-verity"; Label = "store-verity"; CopyBlocks = "auto"; } // fixed verity;
    "20-store-a" = { Type = "usr-x86-64"; Label = "store"; CopyBlocks = "auto"; } // fixed store;
  } // slotB;
}

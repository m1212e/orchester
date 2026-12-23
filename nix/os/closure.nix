# Nothing on the system may bring a shell or an interpreter. bash and Perl are
# checked by the profile in system.nix.
{
  system.forbiddenDependenciesRegexes = [
    "python"
    "openssh"
  ];
}

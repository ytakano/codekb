/* Reproduces the Linux kernel's gen_compile_commands.py shape: the
 * compile_commands entry's "file" field and the command string's trailing
 * source token are DIFFERENT spellings of the same path ("src/main.c" vs
 * "./src/main.c"). The driver must strip the trailing source by resolved
 * path equality, not string equality -- a string compare leaves the
 * database's copy in place, FixedCompilationDatabase appends its own, and
 * clang dies with "expected exactly one compiler job" (this failed all
 * 3,089 kernel defconfig TUs at once). */
int helper(int x) { return x + 1; }
int entry(void) { return helper(41); }

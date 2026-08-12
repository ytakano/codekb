namespace app {

int compute() {
    // Triggers -Wunused-variable, which this fixture's compile_commands.json
    // entry additionally turns into a hard error via -Werror -- exactly the
    // "the project's build enforces warnings-as-errors" scenario measured
    // on Autoware (plan/codekb.md item 24). The driver must still extract
    // this translation unit successfully.
    int unused = 41;
    return 42;
}

}  // namespace app

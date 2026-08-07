namespace app {

#ifdef FEATURE_ON

int compute() {
    return 1;
}

#else

int compute() {
    return 0;
}

#endif

}  // namespace app

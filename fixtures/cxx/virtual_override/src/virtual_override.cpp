namespace app {

struct Base {
    virtual ~Base() = default;
    virtual int run() {
        return 0;
    }
};

struct DerivedA : Base {
    int run() override {
        return 1;
    }
};

struct DerivedB : Base {
    int run() override {
        return 2;
    }
};

struct FinalDerived final : Base {
    int run() override {
        return 3;
    }
};

int invoke(Base& b) {
    return b.run();
}

int invoke_final(FinalDerived& f) {
    return f.run();
}

}  // namespace app

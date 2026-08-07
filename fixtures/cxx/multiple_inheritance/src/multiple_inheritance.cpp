namespace app {

struct Flyer {
    virtual ~Flyer() = default;
    virtual int fly() {
        return 1;
    }
};

struct Swimmer {
    virtual ~Swimmer() = default;
    virtual int swim() {
        return 2;
    }
};

struct Duck : Flyer, Swimmer {
    int fly() override {
        return 10;
    }
    int swim() override {
        return 20;
    }
};

int use_duck(Duck& d) {
    return d.fly() + d.swim();
}

}  // namespace app

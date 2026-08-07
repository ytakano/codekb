namespace app {

template <typename T>
class Container {
public:
    T front() {
        return items_[0];
    }
    T back() {
        return items_[0];
    }

private:
    T items_[1]{};
};

int use_container() {
    Container<int> c;
    return c.front();
}

}  // namespace app

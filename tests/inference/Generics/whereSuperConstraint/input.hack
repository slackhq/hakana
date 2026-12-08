use namespace HH\Lib\{C, Vec};

final class Collection<Tk as arraykey, Tv> {
    public function __construct(protected dict<Tk, Tv> $items) {}

    public function put(Tk $key, Tv $value): this {
        $this->items[$key] = $value;
        return $this;
    }

    public function add(Tv $item): this where Tk super int {
        $this->items[C\count($this->items)] = $item;
        return $this;
    }

    public function unshift(Tv ...$values): this where Tk super int {
        $this->items = dict(Vec\concat($values, vec($this->items)));
        return $this;
    }

    public function addViaPut(Tv $item): this where Tk super int {
        return $this->put(C\count($this->items), $item);
    }

    public function addInClosure(vec<Tv> $items): this where Tk super int {
        $add = (Tv $item): void ==> {
            $this->items[C\count($this->items)] = $item;
        };
        foreach ($items as $item) {
            $add($item);
        }
        return $this;
    }

    public function addString(Tv $item): this where Tk super int {
        $this->items['a'] = $item;
        return $this;
    }

    public function addUnconstrained(Tv $item): this {
        $this->items[C\count($this->items)] = $item;
        return $this;
    }
}

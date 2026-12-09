use type HH\EnumClass\Label;

abstract class NR<TM> {}
final class RL<TM, TV> extends NR<TM> {}

interface HasRel<TR> {
    public static function relation<T>(Label<TR, T> $l): T;
}

final class Country implements HasRel<CR> {
    public static function relation<T>(Label<CR, T> $l): T {
        return CR::valueOf($l);
    }
}

final class Region implements HasRel<RR> {
    public static function relation<T>(Label<RR, T> $l): T {
        return RR::valueOf($l);
    }
}

enum class RR: NR<Region> {
    RL<Region, vec<int>> towns = new RL();
}

enum class CR: NR<Country> {
    RL<Country, vec<int>> posts = new RL();
}

final class Coll<TM> {
    public function __construct(private vec<TM> $items) {}

    public function load<TR>(Label<TR, NR<TM>> ...$l): void where TM as HasRel<TR> {}
}

<<__EntryPoint>>
function g(): void {
    (new Coll(vec[new Country()]))->load(#posts);
    (new Coll(vec[new Region()]))->load(#towns);
}

interface Bound {}
final class U implements Bound {}
interface Prov<T> {}
final class P implements Prov<U> {}
final class Ev<T> {
    public function __construct(public T $u) {}
}
final class Disp<T> {
    public function __construct(public vec<T> $items = vec[]) {}
    public function add(T $item): void { $this->items[] = $item; }
}
final class Broker<T as Bound> {
    public function __construct(
        public Prov<T> $p,
        public ?Disp<Ev<T>> $e = null,
    ) {}
}
<<__EntryPoint>>
function main(): void {
    $d = new Disp<Ev<U>>();
    $b = new Broker(prov(), $d);
    echo \get_class($b);
}
function prov(): Prov<U> { return new P(); }

<<__ConsistentConstruct>>
abstract class UserAction {
    public function __construct(private int $ctx, protected string $user) {}

    public function user(): string {
        return $this->user;
    }
}

final class Ban extends UserAction {}

<<__EntryPoint>>
function main(): void {
    $cls = Ban::class;
    echo (new $cls(1, 'u'))->user();
}

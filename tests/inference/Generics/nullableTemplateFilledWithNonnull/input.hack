// `?TUser` with TUser filled in as `nonnull` is `?nonnull`, not `nonnull`.
final class Manager<TUser as nonnull> {
    private ?(function(?string): Awaitable<?TUser>) $resolver = null;

    public function resolveUsersUsing(
        (function(?string): Awaitable<?TUser>) $resolver,
    ): this {
        $this->resolver = $resolver;
        return $this;
    }

    public function hasResolver(): bool {
        return $this->resolver is nonnull;
    }
}

function root(): Manager<nonnull> {
    return new Manager();
}

function facade(
    (function(?string): Awaitable<?nonnull>) $resolver,
): Manager<nonnull> {
    return root()->resolveUsersUsing($resolver);
}

function main(): bool {
    return facade(async $_ ==> null)->hasResolver();
}

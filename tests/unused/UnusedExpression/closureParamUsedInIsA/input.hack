// Hakana reports $class as unused although is_a() reads it.
function repro_is_a(mixed $event, vec<classname<nonnull>> $classes): bool {
    return \HH\Lib\C\any($classes, $class ==> \is_a($event, $class));
}

function repro_is_a_spread(mixed $event, vec<classname<nonnull>> $classes): bool {
    return \HH\Lib\C\any($classes, $class ==> \is_a($event, ...tuple($class, false)));
}

<<__EntryPoint>>
function repro_main(): void {
    \var_dump(repro_is_a(1, vec[]), repro_is_a_spread(1, vec[]));
}

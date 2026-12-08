type FailCallback = (function(string, optional string): void);

function run(FailCallback $fail): void {
    $fail('a');
    $fail('a', 'b');
    $fail();
    $fail('a', 'b', 'c');
}

function run_inline((function(string, optional string): void) $fail): void {
    $fail('a');
}

function takes_required((function(string, string): void) $fail): void {
    $fail('a', 'b');
}

function pass(
    (function(string, optional string): void) $optional,
    (function(string, string): void) $required,
): void {
    run($optional);
    run($required);
    run(($a, $b = 'b') ==> {
        echo $a.$b;
    });
    run(($a, $b) ==> {
        echo $a.$b;
    });
    run((string $a, string ...$rest) ==> {
        echo $a;
    });
    takes_required($optional);
    takes_required($required);
}

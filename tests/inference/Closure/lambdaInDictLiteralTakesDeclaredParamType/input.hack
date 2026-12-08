// A lambda inside a dict literal takes its parameter type from the
// function's declared return type, as hh infers it.
function takes_dict(dict<string, mixed> $d): int {
    return \HH\Lib\C\count($d);
}

function decoders(): dict<string, (function(dict<string, mixed>): int)> {
    return dict[
        'a' => $settings ==> takes_dict($settings),
    ];
}

function main(): int {
    $decoders = decoders();
    $decoder = $decoders['a'] ?? null;
    return $decoder is null ? 0 : $decoder(dict[]);
}

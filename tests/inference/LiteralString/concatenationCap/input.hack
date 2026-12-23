<<Hakana\SpecialTypes\LiteralString()>>
type LiteralString = string;

function takesLiteralString(LiteralString $s): void {}

function many_interpolations(bool $a): LiteralString {
    $x = $a ? 'a' : 'b';
    // 2^13 = 8,192 combinations (> 4,096 cap). Without the cap, $s is an exact
    // 8,192-element union of 'a'/'b' strings and `$s === 'zzz'` fails with
    // ImpossibleTypeComparison; with the cap, $s widens to TStringWithFlags(true, true).
    $s = <<<EOT
$x$x$x$x$x$x$x$x$x$x$x$x$x
EOT;
    takesLiteralString($s);
    if ($s === 'zzz') {}
    return $s;
}

function all_optional_empty_above_cap(bool $a): LiteralString {
    $e = $a ? '' : 'x';
    // 2^13 = 8,192 combinations, every operand optional-empty: widens to
    // TStringWithFlags(false, true), so comparing to '' is not impossible.
    $opt = "$e$e$e$e$e$e$e$e$e$e$e$e$e";
    takesLiteralString($opt);
    if ($opt === '') {}
    return $opt;
}

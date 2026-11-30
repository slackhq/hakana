function assigned(?shape('a' => shape('b' => int)) $x): dynamic {
    $y = $x as dynamic;
    return $y['a']['b'];
}

function inline(?dict<string, string> $x): dynamic {
    return ($x as dynamic)['a'];
}

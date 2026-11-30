function capture(\HH\Lib\Ref<?shape('outcome' => string)> $recorded): void {
    $recorded->set(shape('outcome' => 'ok'));
}

function foo(): ?string {
    $recorded = new \HH\Lib\Ref(null);
    capture($recorded);
    return $recorded->get()['outcome'] ?? null;
}

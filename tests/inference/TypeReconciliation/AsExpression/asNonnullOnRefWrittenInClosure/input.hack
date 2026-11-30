async function get_result(): Awaitable<shape('ok' => bool, ?'note' => string)> {
    await \HH\Asio\later();
    return shape('ok' => true);
}

async function run((function(): Awaitable<void>) $f): Awaitable<void> {
    await $f();
}

async function assignedInClosure(): Awaitable<bool> {
    $result = new \HH\Lib\Ref(null);
    await run(async () ==> {
        $result->value = await get_result();
    });
    return ($result->value as nonnull)['ok'];
}

async function returnedFromLambda(): Awaitable<bool> {
    $read = async () ==> {
        $report = new \HH\Lib\Ref(null);
        await run(async () ==> {
            $report->value = await get_result();
        });
        return tuple(1, $report->value as nonnull);
    };
    list($_, $report) = await $read();
    return $report['ok'];
}

async function narrowedThenCoalesced(): Awaitable<bool> {
    $captured = new \HH\Lib\Ref(null);
    await run(async () ==> {
        $captured->value = await get_result();
    });
    $req = $captured->value as nonnull;
    $_ = $req['note'] ?? null;
    return $req['ok'];
}

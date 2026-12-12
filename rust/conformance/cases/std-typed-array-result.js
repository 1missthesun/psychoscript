// A typed array besides Uint8Array cannot be the result: it is refused at the boundary, as Uint8Array is.
return { values: new Int16Array([1, 2]) }

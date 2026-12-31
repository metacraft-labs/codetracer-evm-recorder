// SPDX-License-Identifier: MIT

// Creates a contract and calls it. The child is another object: its steps are
// not those of the code below.
object "Maker" {
  code {
    codecopy(0, dataoffset("runtime"), datasize("runtime"))
    return(0, datasize("runtime"))
  }
  object "runtime" {
    code {
      function make() -> child {
        codecopy(0, dataoffset("Child"), datasize("Child"))
        child := create(0, 0, datasize("Child"))
      }
      let child := make()
      if iszero(call(gas(), child, 0, 0, 0, 0, 32)) { revert(0, 0) }
      sstore(0, mload(0))
      return(0, 32)
    }
    object "Child" {
      code {
        codecopy(0, dataoffset("inner"), datasize("inner"))
        return(0, datasize("inner"))
      }
      object "inner" {
        code {
          function triple(x) -> y { y := mul(x, 3) }
          mstore(0, triple(14))
          return(0, 32)
        }
      }
    }
  }
}

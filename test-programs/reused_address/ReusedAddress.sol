// SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;

contract First {
    uint256 internal alpha;

    function set(uint256 value) external {
        alpha = value;
    }
}

contract Second {
    uint256 internal gap;
    uint256 internal beta;

    function set(uint256 value) external {
        beta = value + 1;
    }
}

/// When a call fails, the address of the contract that it created is free
/// again, and the next contract created gets it.
contract ReusedAddress {
    uint256 internal done;
    address internal failed;

    function attempt() external {
        First first = new First();
        first.set(1);
        revert(string(abi.encode(address(first))));
    }

    function run() external {
        try this.attempt() {}
        catch Error(string memory reason) {
            failed = abi.decode(bytes(reason), (address));
        }
        Second second = new Second();
        require(address(second) == failed, "another address");
        second.set(2);
        done = 1;
    }

    /// The second one isn't created by `new`: its code alone tells which it is.
    function fromCode() external {
        try this.attempt() {} catch {}
        bytes memory code = type(Second).runtimeCode;
        // PUSH2 size, DUP1, PUSH1 10, PUSH0, CODECOPY, PUSH0, RETURN.
        bytes memory init =
            abi.encodePacked(hex"61", uint16(code.length), hex"80600a5f395ff3", code);
        address made;
        assembly {
            made := create(0, add(init, 32), mload(init))
        }
        Second(made).set(3);
        done = 1;
    }
}

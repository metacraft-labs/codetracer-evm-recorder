// SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;

/// Events whose topics and data have zeros where a number would lose them.
contract EventWords {
    // The id begins with a zero digit: 0x09950947ad34...
    event Settled(uint256 indexed id, address indexed who, uint256 amount, bool paid);
    event Tagged(bytes32 indexed tag, string note);

    function run() public returns (uint256) {
        emit Settled(0, address(0xA11CE), 2 ** 200 + 1, true);
        emit Settled(type(uint256).max, address(this), 0, false);
        emit Tagged(bytes32(uint256(0x0b)), "nine");
        assembly {
            // Memory was never written up to here, so the logged words are
            // zeros the EVM adds while it executes the LOG.
            log1(0x2000, 0x40, 0x07)
            log0(0x2020, 0x21)
        }
        return 1;
    }
}

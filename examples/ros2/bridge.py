"""把 Bridge 的 PTY 模拟底盘接到 ROS 2。"""
import struct

import rclpy
from geometry_msgs.msg import Twist
from rclpy.executors import ExternalShutdownException
from sensor_msgs.msg import JointState

import trobot


DRIVE = struct.Struct("<I4f")
CMD = struct.Struct("<3f")


def main():
    rclpy.init()
    node = rclpy.create_node("trobot_bridge", namespace="trobot_demo")
    joints = node.create_publisher(JointState, "joint_states", 1)
    try:
        with (
            trobot.Board(uid="0034002E3438511535313039") as board,
            board.receiver(trobot.TX, "drive", DRIVE.size, trobot.LATEST) as drive,
            board.sender("cmd", CMD.size) as cmd,
        ):
            def publish_drive():
                while (event := board.poll_event()) is not None:
                    if event.kind == trobot.WENT_OFFLINE:
                        raise SystemExit("chassis offline, restart the bridge after reconnecting")
                    if event.kind == trobot.WRITE_FAILED:
                        raise SystemExit(f"cmd request {event.request} failed")

                frame = drive.sample(wait=False)
                if frame is None:
                    return
                _, *speed = DRIVE.unpack(frame.data)
                msg = JointState()
                # 模拟板的 sample_us 从启动计时，这里标记 ROS 侧读到样本的时刻。
                msg.header.stamp = node.get_clock().now().to_msg()
                msg.name = ["wheel_0", "wheel_1", "wheel_2", "wheel_3"]
                msg.velocity = speed
                joints.publish(msg)

            def send_cmd(msg):
                cmd.send(CMD.pack(msg.linear.x, msg.linear.y, msg.angular.z))

            node.create_timer(0.01, publish_drive)
            node.create_subscription(Twist, "cmd_vel", send_cmd, 1)
            node.get_logger().info("chassis ready")
            rclpy.spin(node)
    except (KeyboardInterrupt, ExternalShutdownException):
        pass
    finally:
        node.destroy_node()
        rclpy.try_shutdown()


if __name__ == "__main__":
    main()

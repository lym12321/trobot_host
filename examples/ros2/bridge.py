"""把 Bridge 的 PTY 模拟底盘接到 ROS 2。"""
import rclpy
from geometry_msgs.msg import Twist
from rclpy.executors import ExternalShutdownException
from sensor_msgs.msg import JointState

import trobot


def main():
    rclpy.init()
    node = rclpy.create_node("trobot_bridge", namespace="trobot_demo")
    joints = node.create_publisher(JointState, "joint_states", 1)
    try:
        with trobot.Board(uid="0034002E3438511535313039") as board:
            drive = board.subscribe("drive", latest=True)
            cmd = None

            def publish_drive():
                nonlocal cmd
                while (event := board.poll_event()) is not None:
                    if event.kind == trobot.WENT_OFFLINE:
                        if cmd is not None:
                            cmd.close()
                            cmd = None
                        reason = "trobotd disconnected" if board.status == "disconnected" else "chassis offline"
                        node.get_logger().warning(f"{reason}, waiting for feedback")
                    elif event.kind == trobot.WRITE_FAILED:
                        node.get_logger().error(f"cmd request {event.request} failed")

                try:
                    frame = drive.recv(wait=False)
                    if frame is None:
                        return
                    if cmd is None:
                        cmd = board.sender("cmd")
                        node.get_logger().info("chassis ready")
                except trobot.Error as error:
                    if error.code not in (trobot.DISCONNECTED, trobot.OFFLINE, trobot.STALE):
                        raise
                    return
                msg = JointState()
                # 模拟板的 sample_us 从启动计时，这里标记 ROS 侧读到样本的时刻。
                msg.header.stamp = node.get_clock().now().to_msg()
                msg.name = ["wheel_0", "wheel_1", "wheel_2", "wheel_3"]
                msg.velocity = frame.speed
                joints.publish(msg)

            def send_cmd(msg):
                if cmd is None:
                    return
                try:
                    cmd.send(vx=msg.linear.x, vy=msg.linear.y, rotate=msg.angular.z)
                except trobot.Error as error:
                    if error.code not in (trobot.DISCONNECTED, trobot.OFFLINE):
                        raise

            node.create_timer(0.01, publish_drive)
            node.create_subscription(Twist, "cmd_vel", send_cmd, 1)
            rclpy.spin(node)
    except (KeyboardInterrupt, ExternalShutdownException):
        pass
    finally:
        node.destroy_node()
        rclpy.try_shutdown()


if __name__ == "__main__":
    main()
